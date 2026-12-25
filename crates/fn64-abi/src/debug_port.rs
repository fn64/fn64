//! An IS-Viewer style debug port on the cartridge bus: memory at physical
//! `0x13FF_0000`, where a homebrew program writes text at offset 0x20 and then
//! its byte length at offset 0x14.
//!
//! Retail cartridges have no such device, so nothing is attached by default
//! and the window stays open bus. Attaching one is a hardware choice the guest
//! can see: programs probe for it by reading back a word they wrote. The
//! protocol is the one MIT nemu64-test uses (`src/isviewer.rs`).

use std::cell::RefCell;

const BASE: u32 = 0x13ff_0000;
const HALFWORDS: usize = 0x8000;
const LENGTH: usize = 0x14 / 2;
const TEXT: usize = 0x20 / 2;

type TextSink = Box<dyn FnMut(&[u8])>;

struct DebugPort {
    /// As the 16-bit cartridge bus sees it.
    memory: Box<[u16; HALFWORDS]>,
    sink: TextSink,
}

thread_local! {
    static PORT: RefCell<Option<DebugPort>> = const { RefCell::new(None) };
}

/// Attach a debug port to this thread's session. `sink` receives each run of
/// text the guest flushes and must not call back into this crate.
pub fn attach_debug_port(sink: impl FnMut(&[u8]) + 'static) {
    PORT.set(Some(DebugPort {
        memory: Box::new([0; HALFWORDS]),
        sink: Box::new(sink),
    }));
}

pub(crate) fn detach_for_session() {
    PORT.set(None);
}

fn index(physical: u32) -> Option<usize> {
    let offset = physical.checked_sub(BASE)? as usize;
    (offset < HALFWORDS * 2).then_some(offset / 2)
}

/// The two halfwords from a cartridge-bus address on, if a port is attached
/// there.
pub(crate) fn read(physical: u32) -> Option<u32> {
    let at = index(physical)?;
    PORT.with_borrow(|port| {
        let memory = &port.as_ref()?.memory;
        // The halfword after the window, 0x1400_0000, is open bus: its address.
        let next = memory.get(at + 1).copied().unwrap_or(0);
        Some((u32::from(memory[at]) << 16) | u32::from(next))
    })
}

pub(crate) fn write(physical: u32, word: u32) {
    let Some(at) = index(physical) else {
        return;
    };
    PORT.with_borrow_mut(|port| {
        let Some(DebugPort { memory, sink }) = port else {
            return;
        };
        for (slot, half) in memory[at..].iter_mut().zip([word >> 16, word]) {
            *slot = half as u16;
        }
        if at == LENGTH {
            let text: Vec<u8> = memory[TEXT..]
                .iter()
                .flat_map(|half| half.to_be_bytes())
                .take(word as usize)
                .collect();
            sink(&text);
        }
    });
}
