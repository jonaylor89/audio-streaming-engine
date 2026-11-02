//! Tags-only remuxing preserves encoded audio, existing metadata and containers,
//! while explicit encoding, trimming and filtering still use the normal pipeline.

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;

use bytes::Bytes;
use futures::StreamExt;
use tokio::sync::Semaphore;

use streaming_engine::blob::{AudioBuffer, AudioFormat};
use streaming_engine::processor::ffmpeg::{process_audio, process_audio_streaming};
use streaming_engine::streamingpath::params::Params;

use crate::helpers::load_fixture_bytes;

fn tagged_params() -> Params {
    Params {
        tags: Some(HashMap::from([(
            "title".into(),
            "Packet-copy preview".into(),
        )])),
        ..Default::default()
    }
}

fn wav_fixture() -> AudioBuffer {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("uploads/test_tone.wav");
    AudioBuffer::from_bytes(std::fs::read(path).expect("existing WAV fixture should be readable"))
}

fn wav_samples(data: &[u8]) -> &[u8] {
    assert_eq!(&data[..4], b"RIFF");
    assert_eq!(&data[8..12], b"WAVE");
    let mut chunks = &data[12..];
    while chunks.len() >= 8 {
        let len = u32::from_le_bytes(chunks[4..8].try_into().unwrap()) as usize;
        if &chunks[..4] == b"data" {
            return &chunks[8..8 + len];
        }
        chunks = &chunks[8 + len + (len & 1)..];
    }
    panic!("PCM WAV should contain a data chunk");
}

/// Probe over pipes, never temporary audio files. CI's FFmpeg distribution
/// includes ffprobe alongside the shared libraries under FFMPEG_DIR/bin.
fn packet_hashes(data: &[u8]) -> Vec<String> {
    let ffprobe = std::env::var_os("FFMPEG_DIR")
        .map(|dir| PathBuf::from(dir).join("bin/ffprobe"))
        .unwrap_or_else(|| PathBuf::from("ffprobe"));
    let mut child = Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-select_streams",
            "a:0",
            "-show_packets",
            "-show_data_hash",
            "sha256",
            "-show_entries",
            "packet=data_hash",
            "-of",
            "json",
            "-i",
            "pipe:0",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("ffprobe from the FFmpeg installation should be available");
    let mut stdin = child.stdin.take().expect("ffprobe stdin should be piped");
    let output = std::thread::scope(|scope| {
        // Drain probe output while feeding input, so large fixtures cannot
        // deadlock when either pipe fills.
        let writer = scope.spawn(move || stdin.write_all(data));
        let output = child.wait_with_output().expect("ffprobe should finish");
        writer
            .join()
            .expect("fixture writer should not panic")
            .expect("ffprobe should consume the complete fixture");
        output
    });
    assert!(
        output.status.success(),
        "ffprobe failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout)
        .expect("ffprobe should return packet hashes as JSON");
    let hashes: Vec<String> = json["packets"]
        .as_array()
        .expect("audio packets should exist")
        .iter()
        .map(|packet| {
            packet["data_hash"]
                .as_str()
                .expect("each packet should have a SHA-256 hash")
                .to_owned()
        })
        .collect();
    assert!(
        !hashes.is_empty(),
        "the fixture should contain audio packets"
    );
    hashes
}

/// Metadata edits must not create another lossy MP3 generation or discard
/// unrelated source tags, even when the MP3 begins with an ID3 header.
#[tokio::test]
async fn mp3_tags_preserve_compressed_packets_and_existing_metadata() {
    let input = AudioBuffer::from_bytes(load_fixture_bytes());
    assert_eq!(
        input.format(),
        AudioFormat::Mp3,
        "ID3-prefixed MP3 should be recognized"
    );
    let original = ffmpeg::extract_metadata(input.bytes()).unwrap();
    let hashes = packet_hashes(input.as_ref());

    for format in [None, Some(AudioFormat::Mp3)] {
        let params = Params {
            format,
            ..tagged_params()
        };
        let output = process_audio(&input, &params)
            .await
            .expect("tags-only MP3 should remux");
        let metadata = ffmpeg::extract_metadata(output.bytes()).unwrap();
        assert_eq!(output.format(), AudioFormat::Mp3);
        assert_eq!(
            metadata.tags.get("title"),
            params.tags.as_ref().unwrap().get("title")
        );
        assert_eq!(metadata.tags.get("artist"), original.tags.get("artist"));
        assert_eq!(metadata.codec, original.codec);
        assert_eq!(metadata.sample_rate, original.sample_rate);
        assert_eq!(metadata.channels, original.channels);
        assert!(
            packet_hashes(output.as_ref()) == hashes,
            "encoded audio packet hashes must stay identical"
        );
        assert_eq!(
            ffmpeg::decode_to_pcm(output.bytes()).unwrap().samples,
            ffmpeg::decode_to_pcm(input.bytes()).unwrap().samples,
            "gapless trim information and decoded samples must be preserved"
        );
    }
}

/// Tags alone must not implicitly convert WAV to MP3; seek-back header writes
/// must overwrite the RIFF sizes instead of appending corrupt trailer bytes.
#[tokio::test]
async fn wav_tags_preserve_container_samples_and_finalized_header() {
    let input = wav_fixture();
    let output = process_audio(&input, &tagged_params())
        .await
        .expect("tags-only WAV should remux");
    assert_eq!(output.format(), AudioFormat::Wav);
    assert_eq!(&output.as_ref()[..4], b"RIFF");
    let riff_size = u32::from_le_bytes(output.as_ref()[4..8].try_into().unwrap()) as usize;
    assert_eq!(
        riff_size + 8,
        output.len(),
        "RIFF header must contain the final file length"
    );
    let metadata = ffmpeg::extract_metadata(output.bytes()).unwrap();
    assert_eq!(metadata.tags["title"], "Packet-copy preview");
    assert_eq!(metadata.codec.as_deref(), Some("pcm_s16le"));
    assert!(
        wav_samples(output.as_ref()) == wav_samples(input.as_ref()),
        "all PCM samples must remain identical"
    );
}

/// An explicit bitrate must still force encoding rather than being silently
/// ignored by the metadata fast path.
#[tokio::test]
async fn tags_with_explicit_bitrate_still_reencode() {
    let input = AudioBuffer::from_bytes(load_fixture_bytes());
    let params = Params {
        bit_rate: Some(64),
        ..tagged_params()
    };
    let output = process_audio(&input, &params)
        .await
        .expect("tagged bitrate conversion should succeed");
    let metadata = ffmpeg::extract_metadata(output.bytes()).unwrap();
    assert_eq!(metadata.tags["title"], "Packet-copy preview");
    assert!(
        metadata.bit_rate.unwrap() < 100_000,
        "requested 64 kbps should replace the source bitrate"
    );
    assert_ne!(
        packet_hashes(output.as_ref()),
        packet_hashes(input.as_ref())
    );
}

/// Metadata must not cause trimming or filtering to be bypassed.
#[tokio::test]
async fn tags_with_trim_and_volume_still_transform_audio() {
    let input = wav_fixture();
    let params = Params {
        format: Some(AudioFormat::Wav),
        duration: Some(1.0),
        volume: Some(0.5),
        ..tagged_params()
    };
    let output = process_audio(&input, &params)
        .await
        .expect("tagged transform should succeed");
    let samples = wav_samples(output.as_ref());
    let original = wav_samples(input.as_ref());
    let duration = samples.len() as f64 / (2.0 * 44_100.0);
    assert!(
        (duration - 1.0).abs() < 0.1,
        "trim must still apply, got {duration}s"
    );
    let energy: f64 = samples
        .as_chunks::<2>()
        .0
        .iter()
        .map(|s| f64::from(i16::from_le_bytes(*s)).powi(2))
        .sum();
    let original_energy: f64 = original[..samples.len()]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|s| f64::from(i16::from_le_bytes(*s)).powi(2))
        .sum();
    assert!(
        (energy / original_energy - 0.25).abs() < 0.01,
        "volume filter must still apply"
    );
    assert_eq!(
        ffmpeg::extract_metadata(output.bytes()).unwrap().tags["title"],
        "Packet-copy preview"
    );
}

/// A requested format change remains a transcode even if metadata is present.
#[tokio::test]
async fn tags_with_format_change_still_transcode() {
    let params = Params {
        format: Some(AudioFormat::Mp3),
        ..tagged_params()
    };
    let output = process_audio(&wav_fixture(), &params)
        .await
        .expect("tagged format conversion should succeed");
    assert_eq!(output.format(), AudioFormat::Mp3);
    let metadata = ffmpeg::extract_metadata(output.bytes()).unwrap();
    assert_eq!(metadata.codec.as_deref(), Some("mp3"));
    assert_eq!(metadata.tags["title"], "Packet-copy preview");
}

/// The streaming path must also copy MP3 packets and retain its admission
/// permit until remuxing actually finishes.
#[tokio::test]
async fn streamed_mp3_tags_preserve_compressed_packets() {
    let input = AudioBuffer::from_bytes(load_fixture_bytes());
    let semaphore = Arc::new(Semaphore::new(1));
    let permit = semaphore.clone().acquire_owned().await.unwrap();
    let mut stream = process_audio_streaming(&input, &tagged_params(), permit)
        .await
        .unwrap();
    let mut output = Vec::new();
    while let Some(chunk) = stream.next().await {
        output.extend_from_slice(&chunk.expect("remux stream should not fail"));
    }
    assert!(
        packet_hashes(&output) == packet_hashes(input.as_ref()),
        "streamed MP3 audio packet hashes must stay identical"
    );
    assert!(
        ffmpeg::decode_to_pcm(output.clone().into())
            .unwrap()
            .samples
            == ffmpeg::decode_to_pcm(input.bytes()).unwrap().samples,
        "streamed MP3 gapless playback must be preserved"
    );
    assert_eq!(
        ffmpeg::extract_metadata(output.into()).unwrap().tags["title"],
        "Packet-copy preview"
    );
    assert_eq!(semaphore.available_permits(), 1);
}

/// Seek-dependent remux formats must be finalized in memory before delivery,
/// rather than emitting a WAV header that can never be patched.
#[tokio::test]
async fn streamed_wav_tags_produce_a_finalized_container() {
    let input = wav_fixture();
    let permit = Arc::new(Semaphore::new(1)).acquire_owned().await.unwrap();
    let mut stream = process_audio_streaming(&input, &tagged_params(), permit)
        .await
        .unwrap();
    let mut output = Vec::new();
    while let Some(chunk) = stream.next().await {
        output.extend_from_slice(&chunk.expect("WAV remux stream should not fail"));
    }
    let riff_size = u32::from_le_bytes(output[4..8].try_into().unwrap()) as usize;
    assert_eq!(riff_size + 8, output.len());
    let output = Bytes::from(output);
    assert_eq!(
        ffmpeg::extract_metadata(output.clone()).unwrap().tags["title"],
        "Packet-copy preview"
    );
    assert!(
        wav_samples(&output) == wav_samples(input.as_ref()),
        "streamed WAV PCM samples must remain identical"
    );
}

/// Remuxing must copy codec parameters for non-MP3 containers, including Opus
/// in Ogg, rather than choosing the container's default encoder.
#[tokio::test]
async fn tags_preserve_codecs_in_other_supported_containers() {
    let wav = wav_fixture();
    for format in [
        AudioFormat::Flac,
        AudioFormat::Ogg,
        AudioFormat::Opus,
        AudioFormat::M4a,
    ] {
        // All fixture-derived data stays in memory; no audio files are created.
        let source = process_audio(
            &wav,
            &Params {
                format: Some(format),
                sample_rate: Some(48_000),
                // Use Opus in Ogg too: packet copy must not choose Vorbis just
                // because that is this container's default encoder.
                codec: (format == AudioFormat::Ogg).then(|| "libopus".into()),
                ..Default::default()
            },
        )
        .await
        .expect("fixture should encode to the supported source format");
        let source = if format == AudioFormat::M4a {
            // Storage reads infer this container from its real ftyp box offset.
            let source = AudioBuffer::from_bytes(source.into_bytes());
            assert_eq!(source.format(), AudioFormat::M4a);
            source
        } else {
            source
        };
        let original = ffmpeg::extract_metadata(source.bytes()).unwrap();
        let output = process_audio(&source, &tagged_params())
            .await
            .expect("container should remux");
        let metadata = ffmpeg::extract_metadata(output.bytes()).unwrap();
        assert_eq!(output.format(), format);
        assert_eq!(
            metadata.codec, original.codec,
            "{format:?} codec must not change"
        );
        assert_eq!(
            metadata.tags.get("title").map(String::as_str),
            Some("Packet-copy preview"),
            "{format:?} tags"
        );
        if format == AudioFormat::M4a {
            // The native reader is seekable; ffprobe over a pipe cannot
            // reread mdat when the M4A moov atom is at the end.
            assert!(
                ffmpeg::decode_to_pcm(output.bytes()).unwrap().samples
                    == ffmpeg::decode_to_pcm(source.bytes()).unwrap().samples,
                "M4A decoded samples must remain identical"
            );
        } else {
            assert!(
                packet_hashes(output.as_ref()) == packet_hashes(source.as_ref()),
                "{format:?} audio packet hashes must remain identical"
            );
        }
    }
}

/// Ogg metadata lives on its audio stream; incremental remuxing must update
/// those tags without changing Opus packets or treating them as Vorbis.
#[tokio::test]
async fn streamed_ogg_tags_preserve_opus_packets() {
    let source = process_audio(
        &wav_fixture(),
        &Params {
            format: Some(AudioFormat::Ogg),
            codec: Some("libopus".into()),
            sample_rate: Some(48_000),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let permit = Arc::new(Semaphore::new(1)).acquire_owned().await.unwrap();
    let mut stream = process_audio_streaming(&source, &tagged_params(), permit)
        .await
        .unwrap();
    let mut output = Vec::new();
    while let Some(chunk) = stream.next().await {
        output.extend_from_slice(&chunk.expect("Ogg remux stream should not fail"));
    }
    assert!(
        packet_hashes(&output) == packet_hashes(source.as_ref()),
        "Ogg/Opus packet hashes must stay identical"
    );
    let metadata = ffmpeg::extract_metadata(output.into()).unwrap();
    assert_eq!(metadata.codec.as_deref(), Some("opus"));
    assert_eq!(metadata.tags["title"], "Packet-copy preview");
}

/// Consumers that disconnect must get a failed remux, not a false success
/// that could cause a caller to publish an incomplete stored result.
#[test]
fn remux_reports_sink_disconnection() {
    let tags = tagged_params().tags.unwrap();
    let result = ffmpeg::remux_streaming(load_fixture_bytes(), "mp3", &tags, Box::new(|_| false));
    assert!(
        result.is_err(),
        "a rejected remux chunk must report failure"
    );
}

/// Malformed inputs and embedded NUL metadata must return errors, not panic
/// or silently emit a successful partial result.
#[test]
fn remux_rejects_invalid_input_and_metadata() {
    assert!(ffmpeg::remux(Bytes::from_static(b"not audio"), "mp3", &HashMap::new()).is_err());
    for tags in [
        HashMap::from([("title\0bad".into(), "value".into())]),
        HashMap::from([("title".into(), "value\0bad".into())]),
    ] {
        assert!(ffmpeg::remux(load_fixture_bytes(), "mp3", &tags).is_err());
    }
}
