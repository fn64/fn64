//! Diagnostic ports are separate from scanout and drawing state.
//! See HARDWARE-AMBIGUITY, "Register diagnostics and short transfers".

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiagnosticRegisters {
    pub ibist: u32,
    pub tbist: u32,
    pub span_test: bool,
    pub span_addr: u8,
    pub spans: [u32; 128],
    pub line_addr: u8,
    pub lines: [u32; 128],
}

crate::state_struct!(DiagnosticRegisters {
    ibist,
    tbist,
    span_test,
    span_addr,
    spans,
    line_addr,
    lines
});

impl Default for DiagnosticRegisters {
    fn default() -> Self {
        Self {
            ibist: 0,
            tbist: 0,
            span_test: false,
            span_addr: 0,
            spans: [0; 128],
            line_addr: 0,
            lines: [0; 128],
        }
    }
}

pub(super) fn bist_result(command: u32) -> u32 {
    const GO: u32 = 2;
    const DONE: u32 = 4;
    if command & GO != 0 {
        DONE
    } else {
        command & 1
    }
}

impl DiagnosticRegisters {
    pub(super) fn span_data(&self) -> u32 {
        if self.span_test {
            self.spans[usize::from(self.span_addr & 127)]
        } else {
            0
        }
    }

    pub(super) fn write_span(&mut self, value: u32) {
        if self.span_test {
            // Each group of four ports exposes 72 bits, including coverage.
            let addr = usize::from(self.span_addr & 127);
            self.spans[addr] = value & [u32::MAX, u32::MAX, 0xff, 0][addr & 3];
        }
    }

    pub(super) fn line_data(&self, control: u32) -> u32 {
        if control & 0x80 != 0 {
            self.lines[usize::from(self.line_addr & 127)]
        } else {
            0
        }
    }

    pub(super) fn write_line(&mut self, control: u32, value: u32) {
        if control & 0x80 != 0 {
            self.lines[usize::from(self.line_addr & 127)] = value;
        }
    }
}
