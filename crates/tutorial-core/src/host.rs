//! Host bridge for guest code that talks to the platform directly: presenting frames,
//! reading input, and pushing audio. Guest imports: `tutorial_present`,
//! `tutorial_poll_input`, `tutorial_audio_push`.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{bail, Result};

use crate::cpu::CpuContext;
use crate::memory::VirtualMemory;
use crate::shims::HleModule;

/// Largest frame the guest may present (RGBA8).
pub const MAX_FRAME_BYTES: usize = 64 << 20;
/// Audio samples kept while the host drains them; older samples are dropped.
pub const MAX_AUDIO_SAMPLES: usize = 1 << 20;

#[derive(Debug, Clone)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// RGBA8, row-major, top row first.
    pub rgba: Vec<u8>,
}

/// Latest frame presented by the guest; the renderer takes it once per host frame.
pub type FrameSlot = Arc<Mutex<Option<Frame>>>;
/// Bit set of pressed buttons, written by the host's input layer.
pub type InputState = Arc<AtomicU32>;
/// Interleaved signed 16-bit stereo samples waiting for the audio device.
pub type AudioQueue = Arc<Mutex<VecDeque<i16>>>;

pub struct HostModule {
    frames: FrameSlot,
    input: InputState,
    audio: AudioQueue,
}

impl HostModule {
    pub fn new(frames: FrameSlot, input: InputState, audio: AudioQueue) -> Self {
        Self { frames, input, audio }
    }
}

impl HleModule for HostModule {
    fn module_name(&self) -> &'static str {
        "tutorial_host"
    }

    fn call_import(&mut self, name: &str, cpu: &mut CpuContext, mem: &mut VirtualMemory) -> Result<bool> {
        match name {
            // void tutorial_present(const uint8_t *rgba, uint32_t width, uint32_t height)
            "tutorial_present" => {
                let ptr = cpu.arg(0);
                let width = cpu.arg(1) as u32;
                let height = cpu.arg(2) as u32;
                let len = width as usize * height as usize * 4;
                if width == 0 || height == 0 || len > MAX_FRAME_BYTES {
                    bail!("tutorial_present: invalid frame {width}x{height}");
                }
                let rgba = mem.read(ptr, len)?.to_vec();
                if let Ok(mut slot) = self.frames.lock() {
                    *slot = Some(Frame { width, height, rgba });
                }
                cpu.set_return(0);
                Ok(true)
            }
            // uint32_t tutorial_poll_input(void)
            "tutorial_poll_input" => {
                cpu.set_return(self.input.load(Ordering::Relaxed) as u64);
                Ok(true)
            }
            // size_t tutorial_audio_push(const int16_t *samples, size_t count)
            "tutorial_audio_push" => {
                let ptr = cpu.arg(0);
                let count = (cpu.arg(1) as usize).min(MAX_AUDIO_SAMPLES);
                let bytes = mem.read(ptr, count * 2)?;
                let samples: Vec<i16> = bytes
                    .chunks_exact(2)
                    .map(|c| i16::from_le_bytes([c[0], c[1]]))
                    .collect();
                if let Ok(mut queue) = self.audio.lock() {
                    queue.extend(samples);
                    while queue.len() > MAX_AUDIO_SAMPLES {
                        queue.pop_front();
                    }
                }
                cpu.set_return(count as u64);
                Ok(true)
            }
            _ => Ok(false),
        }
    }
}
