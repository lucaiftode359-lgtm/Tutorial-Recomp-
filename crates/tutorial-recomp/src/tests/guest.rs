//! Runs the lifted sample guest without a GPU and checks the frames it presents.
#![cfg(feature = "lifted")]

use std::sync::atomic::AtomicU32;
use std::sync::Arc;

use tutorial_core::host::{AudioQueue, FrameSlot, HostModule};
use tutorial_core::mods::ResourceVfs;
use tutorial_core::posix::PosixModule;
use tutorial_core::shims::ShimRegistry;
use tutorial_core::{pkg, CpuContext, Perms, VirtualMemory};
use tutorial_recomp::{generated, step, StepOutcome};

/// Expected number of frames the sample guest presents before it halts.
const EXPECTED_FRAMES: u32 = 120;

#[test]
fn sample_guest_presents_frames() {
    // A missing ELF must fail the test, not skip it, so CI cannot pass without running the guest.
    let path = std::env::var("TUTORIAL_GUEST_ELF")
        .expect("TUTORIAL_GUEST_ELF must point at the lifted guest ELF");
    assert!(generated::LIFTED, "run tutorial-cli on the guest first");

    let bytes = std::fs::read(path).expect("read guest");
    let mut mem = VirtualMemory::new();
    mem.map("stack", 0x7000_0000, 0x10_0000, Perms::RW).expect("map stack");
    let image = pkg::load_elf(&bytes, &mut mem, 0x0040_0000).expect("load guest");
    let mut cpu = CpuContext::new(image.entry, 0x7010_0000 - 16);

    let frames: FrameSlot = Default::default();
    let audio: AudioQueue = Default::default();
    let mut shims = ShimRegistry::new();
    shims.register(Box::new(PosixModule::new(Arc::new(ResourceVfs::new()))));
    shims.register(Box::new(HostModule::new(
        frames.clone(),
        Arc::new(AtomicU32::new(0)),
        audio,
    )));
    shims.bind_imports(generated::IMPORTS.iter().map(|import| import.name).collect());

    let mut presented = 0u32;
    let mut halted = false;
    for _ in 0..10_000 {
        match step(&mut cpu, &mut mem, &mut shims).expect("guest fault") {
            StepOutcome::Continue => {}
            StepOutcome::Presented => {
                let frame = frames
                    .lock()
                    .expect("lock")
                    .take()
                    .expect("guest presented without a frame in the slot");
                assert_eq!((frame.width, frame.height), (320, 180));
                // Pixel (1, 1) of the gradient.
                let at = (320 + 1) * 4;
                let red = (1 + presented * 2) as u8;
                assert_eq!(&frame.rgba[at..at + 4], &[red, 1, 128, 255]);
                presented += 1;
            }
            StepOutcome::Halted => {
                halted = true;
                break;
            }
        }
    }
    assert!(
        halted,
        "guest did not halt within 10,000 steps after {presented} frames"
    );
    assert_eq!(presented, EXPECTED_FRAMES, "wrong number of presented frames");
}