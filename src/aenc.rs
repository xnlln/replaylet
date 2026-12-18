//! AAC-LC encoder MFT (Microsoft, synchronous): 48 kHz stereo PCM16 -> AAC.

use std::mem::ManuallyDrop;

use windows::Win32::Media::MediaFoundation::*;

use crate::mfutil::{self, AUDIO_RATE, Packet, audio_media_type, enum_mfts, get_blob, sample_bytes};
use crate::util::{Ctx, Res, describe_error};

pub struct AacEncoder {
    mft: IMFTransform,
    out_size: u32,
    provides_samples: bool,
    /// MF_MT_USER_DATA of the output type; the MP4 muxer needs it.
    pub user_data: Vec<u8>,
}

impl AacEncoder {
    pub fn new() -> Res<AacEncoder> {
        let list = enum_mfts(
            MFT_CATEGORY_AUDIO_ENCODER,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            MFMediaType_Audio,
            MFAudioFormat_PCM,
            MFAudioFormat_AAC,
        );
        let act = list.into_iter().next().ok_or("No AAC audio encoder is installed")?;
        unsafe {
            let mft: IMFTransform = act.ActivateObject().ctx("Could not load the AAC encoder")?;
            let out = audio_media_type(&MFAudioFormat_AAC)?;
            mft.SetOutputType(0, &out, 0).ctx("AAC output type")?;
            let input = audio_media_type(&MFAudioFormat_PCM)?;
            mft.SetInputType(0, &input, 0).ctx("AAC input type")?;
            let cur = mft.GetOutputCurrentType(0).ctx("AAC output type")?;
            let user_data = get_blob(&cur, &MF_MT_USER_DATA).ok_or("AAC encoder gave no configuration")?;
            let info = mft.GetOutputStreamInfo(0).ctx("AAC stream info")?;
            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            Ok(AacEncoder {
                mft,
                out_size: info.cbSize.max(8192),
                provides_samples: info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0,
                user_data,
            })
        }
    }

    /// Encodes interleaved stereo PCM; appends finished AAC frames to `out`.
    pub fn encode(&mut self, pcm: &[i16], time: i64, duration: i64, out: &mut Vec<Packet>) -> Res<()> {
        let bytes = unsafe { std::slice::from_raw_parts(pcm.as_ptr() as *const u8, pcm.len() * 2) };
        let s = mfutil::sample_from_bytes(bytes, time, duration)?;
        unsafe { self.mft.ProcessInput(0, &s, 0) }.ctx("Audio encoding failed")?;
        while self.pull(out)? {}
        Ok(())
    }

    pub fn flush(&mut self, out: &mut Vec<Packet>) -> Res<()> {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }
        while self.pull(out)? {}
        Ok(())
    }

    fn pull(&mut self, out: &mut Vec<Packet>) -> Res<bool> {
        unsafe {
            let provided = if self.provides_samples {
                None
            } else {
                let buf = MFCreateMemoryBuffer(self.out_size).ctx("AAC buffer")?;
                let s = MFCreateSample().ctx("AAC sample")?;
                s.AddBuffer(&buf).ctx("AAC sample")?;
                Some(s)
            };
            let mut ob = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(provided),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let r = self.mft.ProcessOutput(0, &mut ob, &mut status);
            let sample = ManuallyDrop::take(&mut ob[0].pSample);
            drop(ManuallyDrop::take(&mut ob[0].pEvents));
            match r {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(false),
                Err(e) => return Err(describe_error("Audio encoding failed", &e)),
            }
            let Some(s) = sample else { return Ok(true) };
            let data = sample_bytes(&s)?;
            if !data.is_empty() {
                out.push(Packet {
                    video: false,
                    key: true,
                    time: s.GetSampleTime().unwrap_or(0),
                    duration: s.GetSampleDuration().unwrap_or(1024 * 10_000_000 / AUDIO_RATE as i64),
                    data: data.into(),
                });
            }
            Ok(true)
        }
    }
}
