// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Type definitions for the VM's servicing state.

pub use state::*;

use crate::worker::FirmwareType;
use anyhow::Context as _;
use cvm_tracing::CVM_ALLOWED;
use vmcore::save_restore::SavedStateBlob;

pub(crate) fn is_kexec_servicing_boot() -> bool {
    kexec_servicing_marker(std::env::var_os("OPENHCL_KEXEC_SERVICING").as_deref())
}

fn kexec_servicing_marker(value: Option<&std::ffi::OsStr>) -> bool {
    value == Some(std::ffi::OsStr::new("1"))
}

impl KexecStagingMemory {
    /// INSTRUMENTATION: log the staging memory. `source` says which instance
    /// staged the kexec.
    pub(crate) fn log(&self, source: &'static str) {
        let lowest = [self.low_extract_kib, self.low_stage_kib, self.low_load_kib]
            .into_iter()
            .filter(|&low| low != 0)
            .min()
            .unwrap_or(0);
        tracing::info!(
            CVM_ALLOWED,
            source,
            igvm_kib = self.igvm_bytes / 1024,
            before_kib = self.before_kib,
            low_extract_kib = self.low_extract_kib,
            low_stage_kib = self.low_stage_kib,
            low_load_kib = self.low_load_kib,
            low_load_non_cma_free_kib = self.low_load_non_cma_free_kib,
            after_load_kib = self.after_load_kib,
            after_close_kib = self.after_close_kib,
            peak_use_kib = self.before_kib.saturating_sub(lowest),
            load_samples = self.load_samples,
            "kexec staging memory"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::ServicingTimings;
    use super::kexec_servicing_marker;
    use mesh::payload::Protobuf;
    use std::ffi::OsStr;
    use test_with_tracing::test;

    #[test]
    fn only_explicit_kexec_marker_disables_cold_boot() {
        assert!(kexec_servicing_marker(Some(OsStr::new("1"))));
        for value in [None, Some(""), Some("0"), Some("true"), Some("1 ")] {
            assert!(!kexec_servicing_marker(value.map(OsStr::new)));
        }
    }

    #[derive(Protobuf)]
    struct TimingEnvelope {
        #[mesh(3)]
        timings: Option<ServicingTimings>,
    }

    #[test]
    fn servicing_timings_survive_serialization() {
        let saved = TimingEnvelope {
            timings: Some(ServicingTimings {
                stop_complete: 100,
                save_complete: 200,
                shutdown_complete: 300,
                flush_complete: 400,
                kexec_staging_memory: Some(super::KexecStagingMemory {
                    igvm_bytes: 1,
                    before_kib: 2,
                    low_extract_kib: 3,
                    low_stage_kib: 4,
                    low_load_kib: 5,
                    low_load_non_cma_free_kib: 6,
                    after_load_kib: 7,
                    after_close_kib: 8,
                    load_samples: 9,
                }),
            }),
        };
        let encoded = mesh::payload::encode(saved);
        let restored: TimingEnvelope = mesh::payload::decode(&encoded).unwrap();
        assert_eq!(mesh::payload::encode(restored), encoded);
    }

    #[test]
    fn servicing_timings_are_optional_on_the_wire() {
        let restored: TimingEnvelope = mesh::payload::decode(&[]).unwrap();
        assert_eq!(restored.timings, None);
    }
}

mod state {
    use mana_driver::save_restore::ManaSavedState;
    use mesh::payload::Protobuf;
    use openhcl_dma_manager::save_restore::OpenhclDmaManagerState;
    use state_unit::SavedStateUnit;
    use vmcore::save_restore::SaveRestore;
    use vmcore::save_restore::SavedStateRoot;

    #[derive(Protobuf, SavedStateRoot)]
    #[mesh(package = "underhill")]
    pub struct ServicingState {
        /// State needed for VM initialization.
        #[mesh(1)]
        pub init_state: ServicingInitState,
        /// Saved state from the state units.
        #[mesh(2)]
        pub units: Vec<SavedStateUnit>,
        /// Optional diagnostic checkpoints from the outgoing instance.
        #[mesh(3)]
        pub timings: Option<ServicingTimings>,
    }

    /// Phase boundaries in hypervisor reference time (100ns), not Linux uptime.
    #[derive(Debug, PartialEq, Eq, Protobuf)]
    #[mesh(package = "underhill")]
    pub struct ServicingTimings {
        #[mesh(1)]
        pub stop_complete: u64,
        #[mesh(2)]
        pub save_complete: u64,
        #[mesh(3)]
        pub shutdown_complete: u64,
        #[mesh(4)]
        pub flush_complete: u64,
        /// VTL2 free memory while the outgoing instance staged the kexec.
        #[mesh(5)]
        pub kexec_staging_memory: Option<KexecStagingMemory>,
    }

    /// INSTRUMENTATION: VTL2 free memory while staging a kexec, in KiB from
    /// `/proc/meminfo`. Zero means not measured.
    #[derive(Debug, Default, PartialEq, Eq, Protobuf)]
    #[mesh(package = "underhill")]
    pub struct KexecStagingMemory {
        /// Size of the received IGVM, in bytes.
        #[mesh(1)]
        pub igvm_bytes: u64,
        /// `MemAvailable` when staging started, with the IGVM received.
        #[mesh(2)]
        pub before_kib: u64,
        /// Lowest `MemAvailable` while extracting the payload from the IGVM.
        #[mesh(3)]
        pub low_extract_kib: u64,
        /// Lowest `MemAvailable` while writing the memfds.
        #[mesh(4)]
        pub low_stage_kib: u64,
        /// Lowest `MemAvailable` during `kexec_file_load`.
        #[mesh(5)]
        pub low_load_kib: u64,
        /// Lowest `MemFree` minus `CmaFree` during `kexec_file_load`: free
        /// memory the kernel's unmovable kexec buffers can use. KHO scratch
        /// counts as CMA.
        #[mesh(6)]
        pub low_load_non_cma_free_kib: u64,
        /// `MemAvailable` after `kexec_file_load`, with the memfds still open.
        #[mesh(7)]
        pub after_load_kib: u64,
        /// `MemAvailable` after the memfds were closed.
        #[mesh(8)]
        pub after_close_kib: u64,
        /// Background samples taken during `kexec_file_load`. Zero means the
        /// low point inside the syscall was not sampled.
        #[mesh(9)]
        pub load_samples: u32,
    }

    /// Servicing state needed to optimize emuplat glue on restore.
    #[derive(Protobuf)]
    #[mesh(package = "underhill")]
    pub struct EmuplatSavedState {
        #[mesh(1)]
        pub rtc_local_clock: <crate::emuplat::local_clock::UnderhillLocalClock as SaveRestore>::SavedState,
        #[mesh(2)]
        pub get_backed_adjust_gpa_range: Option<<crate::emuplat::i440bx_host_pci_bridge::GetBackedAdjustGpaRange as SaveRestore>::SavedState>,
        #[mesh(3)]
        pub netvsp_state: Vec<crate::emuplat::netvsp::SavedState>,
        /// Persisted network adapter index assignments (e.g., MAC-to-index mapping)
        /// used to restore and continue adapter index allocation.
        #[mesh(4)]
        pub network_adapter_index:
            Option<Vec<crate::emuplat::netvsp::NetworkAdapterIndexSavedState>>,
    }

    #[derive(Protobuf)]
    #[mesh(package = "underhill")]
    pub struct NvmeSavedState {
        /// NVMe manager (worker) saved state.
        #[mesh(1)]
        pub nvme_state: crate::nvme_manager::save_restore::NvmeManagerSavedState,
    }

    /// Servicing state for hibernation.
    #[derive(Protobuf)]
    #[mesh(package = "underhill")]
    pub struct HibernateSavedState {
        /// The hibernate token pinned for this VM, carried across servicing so
        /// it is not re-read from VMGS (where it was already consumed) on
        /// restore.
        #[mesh(1)]
        pub token: u64,
    }

    /// Servicing state needed to create the LoadedVm object.
    #[derive(Protobuf)]
    #[mesh(package = "underhill")]
    pub struct ServicingInitState {
        /// The firmware type the VM booted with.
        #[mesh(1)]
        pub firmware_type: Firmware,
        /// The hypervisor reference time when the state units were stopped.
        #[mesh(2)]
        pub vm_stop_reference_time: u64,
        /// The correlation ID to emit with events, activities, etc...
        /// for tracing and diagnostic purposes.
        #[mesh(3)]
        pub correlation_id: Option<guid::Guid>,
        /// Saved state from emuplat glue.
        #[mesh(4)]
        pub emuplat: EmuplatSavedState,
        /// The result of the flush logs request, if there is one.
        #[mesh(5)]
        pub flush_logs_result: Option<FlushLogsResult>,
        /// VMGS related saved state
        #[mesh(6)]
        pub vmgs: Option<(
            vmgs::save_restore::state::SavedVmgsState,
            disk_get_vmgs::save_restore::SavedBlockStorageMetadata,
        )>,
        /// Intercept the host-provided shutdown IC device.
        #[mesh(7)]
        pub overlay_shutdown_device: bool,
        /// Hibernation servicing state.
        #[mesh(8)]
        pub hibernate: Option<HibernateSavedState>,
        /// NVMe saved state.
        #[mesh(10000)]
        pub nvme_state: Option<NvmeSavedState>,
        /// Dma manager state
        #[mesh(10001)]
        pub dma_manager_state: Option<OpenhclDmaManagerState>,
        #[mesh(10002)]
        pub vmbus_client: Option<vmbus_client::SavedState>,
        #[mesh(10003)]
        pub mana_state: Option<Vec<ManaSavedState>>,
    }

    #[derive(Protobuf)]
    #[mesh(package = "underhill")]
    pub struct FlushLogsResult {
        #[mesh(1)]
        pub duration_us: u64,
        #[mesh(2)]
        pub error: Option<String>,
    }

    /// The VM's firmware type.
    #[derive(Copy, Clone, Protobuf)]
    #[mesh(package = "underhill")]
    pub enum Firmware {
        #[mesh(1)]
        Uefi,
        #[mesh(2)]
        Pcat,
        #[mesh(3)]
        None,
    }
}

impl ServicingState {
    /// Update the state with extra data to ensure it can be restored by older
    /// versions of the paravisor.
    pub fn fix_pre_save(&mut self) -> anyhow::Result<()> {
        // Needed to save to release/2411:
        if let Some(client) = &self.init_state.vmbus_client {
            let vmbus_relay = self.units.iter_mut().find(|x| x.name == "vmbus_relay");
            if let Some(relay_unit) = vmbus_relay {
                let relay = relay_unit
                    .state
                    .parse::<vmbus_relay::SavedState>()
                    .context("failed to parse vmbus relay state")?;

                // Append the legacy saved state to the relay unit state so that
                // older versions of the paravisor can see the old fields and
                // restore from them.
                let legacy_relay =
                    vmbus_relay::legacy_saved_state::SavedState::from_relay_and_client(
                        &relay, client,
                    );
                // TODO: extend the blob instead of replacing it so that both
                // the old and new relay state fields are available, for cross
                // compatibility.
                relay_unit.state = SavedStateBlob::new(legacy_relay);
                // TODO: once the new vmbus client state has stabilized and the
                // TODO above has been addressed, remove this.
                self.init_state.vmbus_client = None;
            }
        }
        Ok(())
    }

    /// Update state that may be coming from older versions of the paravisor to
    /// ensure it can be restored by the current version.
    pub fn fix_post_restore(&mut self) -> anyhow::Result<()> {
        // Needed to restore from release/2411.
        if self.init_state.vmbus_client.is_none() {
            let vmbus_relay = self.units.iter_mut().find(|x| x.name == "vmbus_relay");
            if let Some(relay_unit) = vmbus_relay {
                // Compute the new relay and client saved states from the legacy
                // saved state.
                let mut relay = relay_unit
                    .state
                    .parse::<vmbus_relay::legacy_saved_state::SavedState>()?;
                relay_unit.state = SavedStateBlob::new(relay.relay_saved_state());
                self.init_state.vmbus_client = Some(relay.client_saved_state());
            }
        }
        Ok(())
    }
}

impl From<FirmwareType> for Firmware {
    fn from(value: FirmwareType) -> Self {
        match value {
            FirmwareType::Uefi => Self::Uefi,
            FirmwareType::Pcat => Self::Pcat,
            FirmwareType::None => Self::None,
        }
    }
}

impl From<Firmware> for FirmwareType {
    fn from(value: Firmware) -> Self {
        match value {
            Firmware::Uefi => Self::Uefi,
            Firmware::Pcat => Self::Pcat,
            Firmware::None => Self::None,
        }
    }
}

#[expect(clippy::option_option)]
pub mod transposed {
    use super::*;
    use mana_driver::save_restore::ManaSavedState;
    use openhcl_dma_manager::save_restore::OpenhclDmaManagerState;
    use vmcore::save_restore::SaveRestore;

    /// A transposed `Option<ServicingInitState>`, where each field of
    /// `ServicingInitState` gets wrapped in an `Option`
    #[derive(Default)]
    pub struct OptionServicingInitState {
        pub firmware_type: Option<Firmware>,
        pub vm_stop_reference_time: Option<u64>,
        pub emuplat: OptionEmuplatSavedState,
        pub mana_state: Option<Vec<ManaSavedState>>,
        pub flush_logs_result: Option<Option<FlushLogsResult>>,
        pub vmgs: Option<(
            vmgs::save_restore::state::SavedVmgsState,
            disk_get_vmgs::save_restore::SavedBlockStorageMetadata,
        )>,
        pub overlay_shutdown_device: Option<bool>,
        pub hibernate: Option<Option<HibernateSavedState>>,
        pub nvme_state: Option<Option<NvmeSavedState>>,
        pub dma_manager_state: Option<Option<OpenhclDmaManagerState>>,
        pub vmbus_client: Option<Option<vmbus_client::SavedState>>,
    }

    /// A transposed `Option<EmuplatSavedState>`, where each field of
    /// `EmuplatSavedState` gets wrapped in an `Option`
    #[derive(Default)]
    pub struct OptionEmuplatSavedState {
        pub rtc_local_clock: Option<<crate::emuplat::local_clock::UnderhillLocalClock as SaveRestore>::SavedState>,
        pub get_backed_adjust_gpa_range: Option<Option<<crate::emuplat::i440bx_host_pci_bridge::GetBackedAdjustGpaRange as SaveRestore>::SavedState>>,
        pub netvsp_state: Option<Vec<crate::emuplat::netvsp::SavedState>>,
        pub network_adapter_index:
            Option<Vec<crate::emuplat::netvsp::NetworkAdapterIndexSavedState>>,
    }

    impl From<Option<ServicingInitState>> for OptionServicingInitState {
        fn from(state: Option<ServicingInitState>) -> Self {
            if let Some(state) = state {
                let ServicingInitState {
                    firmware_type,
                    vm_stop_reference_time,
                    correlation_id: _correlation_id,
                    emuplat:
                        EmuplatSavedState {
                            rtc_local_clock,
                            get_backed_adjust_gpa_range,
                            netvsp_state,
                            network_adapter_index,
                        },
                    flush_logs_result,
                    vmgs,
                    overlay_shutdown_device,
                    hibernate,
                    nvme_state,
                    mana_state,
                    dma_manager_state,
                    vmbus_client,
                } = state;

                OptionServicingInitState {
                    firmware_type: Some(firmware_type),
                    vm_stop_reference_time: Some(vm_stop_reference_time),
                    emuplat: OptionEmuplatSavedState {
                        rtc_local_clock: Some(rtc_local_clock),
                        get_backed_adjust_gpa_range: Some(get_backed_adjust_gpa_range),
                        netvsp_state: Some(netvsp_state),
                        network_adapter_index,
                    },
                    flush_logs_result: Some(flush_logs_result),
                    vmgs,
                    overlay_shutdown_device: Some(overlay_shutdown_device),
                    hibernate: Some(hibernate),
                    nvme_state: Some(nvme_state),
                    mana_state,
                    dma_manager_state: Some(dma_manager_state),
                    vmbus_client: Some(vmbus_client),
                }
            } else {
                OptionServicingInitState::default()
            }
        }
    }
}
