//! Media Foundation helpers shared by the encoders and the MP4 muxer.

use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::core::{GUID, PWSTR};

use crate::config::Codec;
use crate::util::{Ctx, Res};

pub const AUDIO_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u32 = 2;
/// AAC bitrate in bytes/s (24000 = 192 kbps).
pub const AAC_BYTES_PER_SEC: u32 = 24_000;

/// One encoded access unit (H.264/HEVC frame or AAC frame). Times are in 100 ns
/// units relative to the pipeline start.
#[derive(Clone)]
pub struct Packet {
    pub video: bool,
    pub key: bool,
    pub time: i64,
    pub duration: i64,
    pub data: Vec<u8>,
}

/// What a muxer needs to know to write the streams (passthrough, no re-encode).
#[derive(Clone)]
pub struct Formats {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub kbps: u32,
    pub codec: Codec,
    /// Parameter sets in Annex-B form (H.264 SPS+PPS, HEVC VPS+SPS+PPS),
    /// learned from the first keyframe.
    pub video_header: Vec<u8>,
    /// AAC `MF_MT_USER_DATA` (HEAACWAVEINFO tail + AudioSpecificConfig), None = no audio.
    pub audio: Option<Vec<u8>>,
}

pub fn attrs(n: u32) -> Res<IMFAttributes> {
    let mut a: Option<IMFAttributes> = None;
    unsafe { MFCreateAttributes(&mut a, n) }.ctx("MFCreateAttributes")?;
    a.ok_or_else(|| "MFCreateAttributes returned nothing".into())
}

fn pack(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | lo as u64
}

pub fn video_media_type(subtype: &GUID, w: u32, h: u32, fps: u32) -> Res<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType().ctx("MFCreateMediaType")?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).ctx("media type")?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype).ctx("media type")?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h)).ctx("media type")?;
        t.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1)).ctx("media type")?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1)).ctx("media type")?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).ctx("media type")?;
        // BT.709 limited range: matches what the video processor writes.
        t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32).ctx("media type")?;
        t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32).ctx("media type")?;
        t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32).ctx("media type")?;
        t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32).ctx("media type")?;
        Ok(t)
    }
}

pub fn codec_subtype(c: Codec) -> GUID {
    match c {
        Codec::H264 => MFVideoFormat_H264,
        Codec::Hevc => MFVideoFormat_HEVC,
    }
}

/// Encoded video media type (encoder output, and MP4 passthrough input).
pub fn video_out_type(f: &Formats) -> Res<IMFMediaType> {
    let t = video_media_type(&codec_subtype(f.codec), f.width, f.height, f.fps)?;
    let profile = match f.codec {
        Codec::H264 => eAVEncH264VProfile_High.0 as u32,
        Codec::Hevc => eAVEncH265VProfile_Main_420_8.0 as u32,
    };
    unsafe {
        t.SetUINT32(&MF_MT_AVG_BITRATE, f.kbps * 1000).ctx("bitrate")?;
        t.SetUINT32(&MF_MT_MPEG2_PROFILE, profile).ctx("profile")?;
        if !f.video_header.is_empty() {
            t.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &f.video_header).ctx("sequence header")?;
        }
    }
    Ok(t)
}

pub fn audio_media_type(subtype: &GUID) -> Res<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType().ctx("MFCreateMediaType")?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).ctx("audio type")?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype).ctx("audio type")?;
        t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16).ctx("audio type")?;
        t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_RATE).ctx("audio type")?;
        t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, AUDIO_CHANNELS).ctx("audio type")?;
        if *subtype == MFAudioFormat_PCM {
            t.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 2 * AUDIO_CHANNELS).ctx("pcm type")?;
            t.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 2 * AUDIO_CHANNELS * AUDIO_RATE).ctx("pcm type")?;
        } else {
            t.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, AAC_BYTES_PER_SEC).ctx("aac type")?;
            t.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0).ctx("aac type")?; // raw AAC
        }
        Ok(t)
    }
}

pub fn get_string(a: &IMFAttributes, key: &GUID) -> Option<String> {
    unsafe {
        let mut p = PWSTR::null();
        let mut len = 0u32;
        a.GetAllocatedString(key, &mut p, &mut len).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as _));
        s
    }
}

pub fn get_blob(a: &IMFAttributes, key: &GUID) -> Option<Vec<u8>> {
    unsafe {
        let n = a.GetBlobSize(key).ok()?;
        let mut v = vec![0u8; n as usize];
        a.GetBlob(key, &mut v, None).ok()?;
        Some(v)
    }
}

/// Lists MFTs of a category that convert `input` -> `output`.
pub fn enum_mfts(category: GUID, flags: MFT_ENUM_FLAG, major: GUID, input: GUID, output: GUID) -> Vec<IMFActivate> {
    unsafe {
        let i = MFT_REGISTER_TYPE_INFO { guidMajorType: major, guidSubtype: input };
        let o = MFT_REGISTER_TYPE_INFO { guidMajorType: major, guidSubtype: output };
        let mut arr: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut n = 0u32;
        if MFTEnumEx(category, flags, Some(&i), Some(&o), &mut arr, &mut n).is_err() || arr.is_null() {
            return Vec::new();
        }
        let mut v = Vec::new();
        for k in 0..n as usize {
            if let Some(a) = (*arr.add(k)).take() {
                v.push(a);
            }
        }
        CoTaskMemFree(Some(arr as _));
        v
    }
}

/// Wraps bytes in a new MF sample.
pub fn sample_from_bytes(data: &[u8], time: i64, duration: i64) -> Res<IMFSample> {
    unsafe {
        let n = data.len().max(1) as u32;
        let buf = MFCreateMemoryBuffer(n).ctx("MFCreateMemoryBuffer")?;
        let mut p = std::ptr::null_mut();
        buf.Lock(&mut p, None, None).ctx("buffer lock")?;
        std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
        buf.Unlock().ctx("buffer unlock")?;
        buf.SetCurrentLength(data.len() as u32).ctx("buffer length")?;
        let s = MFCreateSample().ctx("MFCreateSample")?;
        s.AddBuffer(&buf).ctx("AddBuffer")?;
        s.SetSampleTime(time).ctx("sample time")?;
        s.SetSampleDuration(duration).ctx("sample duration")?;
        Ok(s)
    }
}

/// Copies the payload of an MF sample.
pub fn sample_bytes(s: &IMFSample) -> Res<Vec<u8>> {
    with_sample_bytes(s, |data| data.to_vec())
}

/// The slice cannot escape the lock or outlive the sample.
pub fn with_sample_bytes<T>(s: &IMFSample, f: impl FnOnce(&[u8]) -> T) -> Res<T> {
    unsafe {
        let buf = s.ConvertToContiguousBuffer().ctx("ConvertToContiguousBuffer")?;
        let mut p = std::ptr::null_mut();
        let mut len = 0u32;
        buf.Lock(&mut p, None, Some(&mut len)).ctx("buffer lock")?;
        let v = f(if len == 0 { &[] } else { std::slice::from_raw_parts(p, len as usize) });
        let _ = buf.Unlock();
        Ok(v)
    }
}

/// Extracts the parameter-set NAL units from an Annex-B keyframe:
/// H.264 SPS (7) + PPS (8); HEVC VPS (32) + SPS (33) + PPS (34).
pub fn param_sets(codec: Codec, data: &[u8]) -> Option<Vec<u8>> {
    let mut starts = Vec::new(); // (start code pos, payload pos)
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            let sc = if i > 0 && data[i - 1] == 0 { i - 1 } else { i };
            starts.push((sc, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    let wanted: &[u8] = match codec {
        Codec::H264 => &[7, 8],
        Codec::Hevc => &[32, 33, 34],
    };
    let mut out = Vec::new();
    let mut found = 0u32;
    for (k, &(_, payload)) in starts.iter().enumerate() {
        let end = starts.get(k + 1).map(|s| s.0).unwrap_or(data.len());
        if payload >= end {
            continue;
        }
        let t = match codec {
            Codec::H264 => data[payload] & 0x1f,
            Codec::Hevc => (data[payload] >> 1) & 0x3f,
        };
        if let Some(i) = wanted.iter().position(|&w| w == t) {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(&data[payload..end]);
            found |= 1 << i;
        }
    }
    (found == (1 << wanted.len()) - 1).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_h264_parameter_sets() {
        // SPS (7) and PPS (8) with both kinds of start code, then a picture (5).
        let data = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 1, 0x65, 9, 9];
        let want = vec![0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3];
        assert_eq!(param_sets(Codec::H264, &data), Some(want));
    }

    #[test]
    fn an_incomplete_header_is_not_used() {
        assert_eq!(param_sets(Codec::H264, &[0, 0, 1, 0x67, 1, 2]), None);
        assert_eq!(param_sets(Codec::H264, &[]), None);
        assert_eq!(param_sets(Codec::H264, &[0, 0, 1]), None);
        // HEVC also needs a VPS (32) next to its SPS (33) and PPS (34).
        assert_eq!(param_sets(Codec::Hevc, &[0, 0, 1, 33 << 1, 1, 0, 0, 1, 34 << 1, 1]), None);
        assert!(param_sets(Codec::Hevc, &[0, 0, 1, 32 << 1, 1, 0, 0, 1, 33 << 1, 1, 0, 0, 1, 34 << 1, 1]).is_some());
    }
}
