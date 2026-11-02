//! Metadata-only remuxing without decoding or re-encoding audio packets.

use std::collections::HashMap;
use std::ptr;

use bytes::Bytes;
use ffmpeg_sys::*;
use tracing::instrument;

use crate::error::{check, FfmpegError};
use crate::handle::Packet;
use crate::io::{ChunkSink, InputContext, OutputContext, OutputWrite, StreamingOutputContext};

/// Copy the selected audio stream into a container and update its metadata.
///
/// Existing format/stream tags are retained unless overridden. Like the
/// transcoding pipeline, this selects the best audio stream and omits other
/// streams. Callers must only use this when no audio transformation is needed.
#[instrument(skip(data, metadata))]
pub fn remux(
    data: Bytes,
    output_format: &str,
    metadata: &HashMap<String, String>,
) -> Result<Vec<u8>, FfmpegError> {
    crate::init();
    let size_hint = data.len();
    let input = InputContext::open(data)?;
    let mut output = OutputContext::open_with_capacity(output_format, size_hint)?;
    remux_to_output(input, metadata, &mut output)?;
    Ok(output.take_output())
}

/// Remux Ogg into sequential chunks, or deliver one finalized buffered chunk
/// for containers that need seek-back writes. This includes MP3's Xing header:
/// buffering preserves its final duration and gapless playback information.
#[instrument(skip(data, metadata, sink))]
pub fn remux_streaming(
    data: Bytes,
    output_format: &str,
    metadata: &HashMap<String, String>,
    mut sink: ChunkSink,
) -> Result<(), FfmpegError> {
    crate::init();
    if output_format != "ogg" {
        let bytes = remux(data, output_format, metadata)?;
        return if sink(Bytes::from(bytes)) {
            Ok(())
        } else {
            Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "consumer disconnected").into())
        };
    }

    let input = InputContext::open(data)?;
    let mut output = StreamingOutputContext::open(output_format, sink)?;
    remux_to_output(input, metadata, &mut output)?;
    output.flush()
}

fn remux_to_output(
    input: InputContext,
    metadata: &HashMap<String, String>,
    output: &mut impl OutputWrite,
) -> Result<(), FfmpegError> {
    let audio_stream_idx = input.find_audio_stream()?;
    let in_stream = input.stream(audio_stream_idx);
    let out_stream = output.add_audio_stream(ptr::null())?;
    let out_format = output.format_ctx();

    // Copy codec parameters: the packet loop needs no decoder/encoder contexts.
    unsafe {
        check(
            avcodec_parameters_copy((*out_stream).codecpar, (*in_stream).codecpar),
            "avcodec_parameters_copy",
        )?;
        (*(*out_stream).codecpar).codec_tag = 0;
        (*out_stream).time_base = (*in_stream).time_base;
        check(
            av_dict_copy(
                &mut (*out_format).metadata,
                (*input.format_ctx()).metadata,
                0,
            ),
            "av_dict_copy (format metadata)",
        )?;
        check(
            av_dict_copy(&mut (*out_stream).metadata, (*in_stream).metadata, 0),
            "av_dict_copy (stream metadata)",
        )?;
    }
    for (key, value) in metadata {
        let key_c = std::ffi::CString::new(key.as_str())
            .map_err(|_| FfmpegError::InvalidParameter("metadata key contains NUL".into()))?;
        let value_c = std::ffi::CString::new(value.as_str())
            .map_err(|_| FfmpegError::InvalidParameter("metadata value contains NUL".into()))?;
        output.set_metadata(key, value)?;
        // Ogg and some other muxers take tags from the stream dictionary.
        check(
            unsafe {
                av_dict_set(
                    &mut (*out_stream).metadata,
                    key_c.as_ptr(),
                    value_c.as_ptr(),
                    0,
                )
            },
            "av_dict_set (stream metadata)",
        )?;
    }
    output.write_header()?;

    let mut packet = Packet::new()?;
    loop {
        let ret = unsafe { av_read_frame(input.format_ctx(), packet.as_mut_ptr()) };
        if ffmpeg_sys::is_eof(ret) {
            break;
        }
        check(ret, "av_read_frame (remux)")?;
        if packet.stream_index() as usize != audio_stream_idx {
            packet.unref();
            continue;
        }
        unsafe {
            // Muxers may change the output time base when writing the header.
            av_packet_rescale_ts(
                packet.as_mut_ptr(),
                (*in_stream).time_base,
                (*out_stream).time_base,
            );
            (*packet.as_mut_ptr()).stream_index = (*out_stream).index;
            (*packet.as_mut_ptr()).pos = -1;
        }
        output.write_packet(packet.as_mut_ptr())?;
        packet.unref();
    }
    output.write_trailer()
}
