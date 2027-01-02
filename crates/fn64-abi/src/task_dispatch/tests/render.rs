use super::*;

pub(super) fn install_running_task_lineage(
    task_addr: RdramAddr,
    admission_generation: RspTaskAdmissionGeneration,
) {
    with_host(|host| {
        host.rsp_task_lineages.insert(
            task_addr.offset(),
            RspTaskLineage {
                admission_generation,
                original_header: OsTaskHeader::default(),
                data_identity: None,
                phase: RspTaskLineagePhase::Running,
            },
        );
    });
}

pub(super) fn prepare_renderer_rdram(rdram: &mut Vec<u8>) {
    rdram.resize(fn64_runtime::rdram::DEFAULT_RDRAM_SIZE, 0);
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });
}

#[cfg(feature = "render-test-support")]
pub mod raw_dpc_session_integration;
