pub(crate) mod adapter_selection;
pub(crate) mod callback;
pub(crate) mod pass_timing;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HeadlessBackend {
    #[default]
    AnyNative,
}

impl HeadlessBackend {
    pub(crate) fn wgpu_backends(self) -> wgpu::Backends {
        adapter_selection::backends_for_request(self.native_wgpu_backends())
    }

    /// The mask this variant names on hardware, before
    /// `FN64_WGPU_SOFTWARE_ADAPTER` gets a say. Split out so the software
    /// rewrite has an un-rewritten input to be tested against.
    pub(crate) fn native_wgpu_backends(self) -> wgpu::Backends {
        wgpu::Backends::METAL | wgpu::Backends::VULKAN | wgpu::Backends::DX12
    }
}
