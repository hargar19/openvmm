// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Code to read and validate runtime parameters. These come from a variety of
//! sources, such as the host or openhcl_boot.
//!
//! Note that host provided IGVM parameters are untrusted and dynamic at
//! runtime, unlike measured config. Parameters provided by openhcl_boot are
//! expected to be already validated by the bootloader.

use crate::nvme_manager::save_restore_helpers::VPInterruptState;
use anyhow::Context;
use bootloader_fdt_parser::IsolationType;
use bootloader_fdt_parser::ParsedBootDtInfo;
use cvm_tracing::CVM_ALLOWED;
use hvdef::HV_PAGE_SIZE;
use inspect::Inspect;
use loader_defs::paravisor::PARAVISOR_CONFIG_PPTT_PAGE_INDEX;
use loader_defs::paravisor::PARAVISOR_CONFIG_SLIT_PAGE_INDEX;
use loader_defs::paravisor::PARAVISOR_MEASURED_VTL2_CONFIG_PAGE_INDEX;
use loader_defs::paravisor::PARAVISOR_RESERVED_VTL2_SNP_CPUID_PAGE_INDEX;
use loader_defs::paravisor::PARAVISOR_RESERVED_VTL2_SNP_CPUID_SIZE_PAGES;
use loader_defs::paravisor::PARAVISOR_RESERVED_VTL2_SNP_SECRETS_PAGE_INDEX;
use loader_defs::paravisor::PARAVISOR_RESERVED_VTL2_SNP_SECRETS_SIZE_PAGES;
#[cfg(feature = "product_policy")]
use loader_defs::paravisor::PRODUCT_POLICY_INLINE_OFFSET;
#[cfg(feature = "product_policy")]
use loader_defs::paravisor::PRODUCT_POLICY_MAX_SIZE_BYTES;
use loader_defs::paravisor::ParavisorMeasuredVtl2Config;
use loader_defs::shim::MemoryVtlType;
use memory_range::MemoryRange;
use sparse_mmap::SparseMapping;
use string_page_buf::StringBuffer;
use vm_topology::memory::MemoryRangeWithNode;
use zerocopy::Immutable;
use zerocopy::IntoBytes;
use zerocopy::KnownLayout;

/// Structure that holds parameters provided at runtime. Some are read from the
/// guest address space, and others from openhcl_boot provided via devicetree.
#[derive(Debug, Inspect)]
pub struct RuntimeParameters {
    parsed_openhcl_boot: ParsedBootDtInfo,
    slit: Option<Vec<u8>>,
    pptt: Option<Vec<u8>>,
    cvm_cpuid_info: Option<Vec<u8>>,
    snp_secrets: Option<Vec<u8>>,
    #[inspect(iter_by_index)]
    bootshim_logs: Vec<String>,
    bootshim_log_dropped: u16,
}

impl RuntimeParameters {
    /// The overall memory map of the partition provided by the bootloader,
    /// including VTL2.
    pub fn partition_memory_map(&self) -> &[bootloader_fdt_parser::AddressRange] {
        &self.parsed_openhcl_boot.partition_memory_map
    }

    /// The parsed settings from device tree provided by openhcl_boot.
    pub fn parsed_openhcl_boot(&self) -> &ParsedBootDtInfo {
        &self.parsed_openhcl_boot
    }

    /// A sorted slice representing the memory used by VTL2.
    pub fn vtl2_memory_map(&self) -> &[MemoryRangeWithNode] {
        &self.parsed_openhcl_boot.vtl2_memory
    }

    /// The VM's ACPI SLIT table provided by the host.
    pub fn slit(&self) -> Option<&[u8]> {
        self.slit.as_deref()
    }

    /// The VM's ACPI PPTT table provided by the host.
    pub fn pptt(&self) -> Option<&[u8]> {
        self.pptt.as_deref()
    }

    /// The hardware supplied cpuid information for a CVM.
    pub fn cvm_cpuid_info(&self) -> Option<&[u8]> {
        self.cvm_cpuid_info.as_deref()
    }
    pub fn snp_secrets(&self) -> Option<&[u8]> {
        self.snp_secrets.as_deref()
    }

    /// The memory ranges to use for the private pool
    pub fn private_pool_ranges(&self) -> &[MemoryRangeWithNode] {
        &self.parsed_openhcl_boot.private_pool_ranges
    }
}

/// Structure that holds the read IGVM parameters from the guest address space.
#[derive(Debug, Inspect)]
pub struct MeasuredVtl2Info {
    #[inspect(with = "inspect_helpers::accepted_regions")]
    accepted_regions: Vec<MemoryRange>,
    pub vtom_offset_bit: Option<u8>,
    /// Per-VM measured product policy. Built once during VTL2
    /// config read and cloned into `LoadedVm`.
    #[cfg(feature = "product_policy")]
    measured_product_policy: product_policy::MeasuredProductPolicy,
}

impl MeasuredVtl2Info {
    pub fn accepted_regions(&self) -> &[MemoryRange] {
        &self.accepted_regions
    }

    #[cfg(feature = "product_policy")]
    pub fn measured_product_policy(&self) -> &product_policy::MeasuredProductPolicy {
        &self.measured_product_policy
    }
}

/// Map of the portion of memory that contains the VTL2 parameters to read.
///
/// If configured, on drop this mapping zeroes out the specified config ranges,
/// except for any range it was told to keep.
struct Vtl2ParamsMap<'a> {
    mapping: SparseMapping,
    zero_on_drop: bool,
    ranges: &'a [MemoryRange],
    keep: Option<MemoryRange>,
}

impl<'a> Vtl2ParamsMap<'a> {
    fn new_internal(
        ranges: &'a [MemoryRange],
        writeable: bool,
        zero_on_drop: bool,
    ) -> anyhow::Result<Self> {
        // No overlaps.
        if let Some((l, r)) = ranges
            .iter()
            .zip(ranges.iter().skip(1))
            .find(|(l, r)| r.start() < l.end())
        {
            anyhow::bail!("range {r} overlaps {l}");
        }

        tracing::trace!("requested mapping ranges {:x?}", ranges);

        let base = ranges.first().context("no ranges")?.start();
        let size = ranges.last().unwrap().end() - base;

        let mapping = SparseMapping::new(size as usize)
            .context("failed to create a sparse mapping for vtl2params")?;

        let writeable = writeable || zero_on_drop;
        let dev_mem = fs_err::OpenOptions::new()
            .read(true)
            .write(writeable)
            .open("/dev/mem")?;
        for range in ranges {
            mapping
                .map_file(
                    (range.start() - base) as usize,
                    range.len() as usize,
                    dev_mem.file(),
                    range.start(),
                    writeable,
                )
                .context("failed to memory map igvm parameters")?;
        }

        Ok(Self {
            mapping,
            ranges,
            zero_on_drop,
            keep: None,
        })
    }

    /// Do not zero `keep` on drop.
    fn keeping(mut self, keep: MemoryRange) -> Self {
        self.keep = Some(keep);
        self
    }

    fn new(config_ranges: &'a [MemoryRange], zero_on_drop: bool) -> anyhow::Result<Self> {
        Self::new_internal(config_ranges, false, zero_on_drop)
    }

    // TODO: Consider not using /dev/mem and instead using mshv_vtl_low, which
    // would require not describing the memory to the kernel in the E820 map.
    fn new_writeable(ranges: &'a [MemoryRange]) -> anyhow::Result<Self> {
        Self::new_internal(ranges, true, false)
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> anyhow::Result<()> {
        Ok(self.mapping.write_at(offset, buf)?)
    }

    fn read_at(&self, offset: usize, buf: &mut [u8]) -> anyhow::Result<()> {
        Ok(self.mapping.read_at(offset, buf)?)
    }

    fn read_plain<T: IntoBytes + zerocopy::FromBytes + Immutable + KnownLayout>(
        &self,
        offset: usize,
    ) -> anyhow::Result<T> {
        Ok(self.mapping.read_plain(offset)?)
    }
}

impl Drop for Vtl2ParamsMap<'_> {
    fn drop(&mut self) {
        if self.zero_on_drop {
            let base = self
                .ranges
                .first()
                .expect("already checked that there is at least one range")
                .start();

            for range in memory_range::subtract_ranges(self.ranges.iter().copied(), self.keep) {
                self.mapping
                    .fill_at((range.start() - base) as usize, 0, range.len() as usize)
                    .unwrap();
            }
        }
    }
}

/// Write persisted info into the bootshim described persisted region.
pub fn write_persisted_info(
    parsed: &ParsedBootDtInfo,
    interrupt_state: VPInterruptState,
) -> anyhow::Result<()> {
    use loader_defs::shim::PersistedStateHeader;
    use loader_defs::shim::save_restore::MemoryEntry;
    use loader_defs::shim::save_restore::MmioEntry;
    use loader_defs::shim::save_restore::SavedState;

    tracing::trace!(
        protobuf_region = ?parsed.vtl2_persisted_protobuf_region,
        "writing persisted protobuf"
    );

    let ranges = [parsed.vtl2_persisted_protobuf_region];
    let mapping =
        Vtl2ParamsMap::new_writeable(&ranges).context("failed to map persisted protobuf region")?;

    let VPInterruptState {
        vps_with_mapped_interrupts_no_io: cpus_with_mapped_interrupts_no_io,
        vps_with_outstanding_io: cpus_with_outstanding_io,
    } = interrupt_state;

    // Create the serialized data to write.
    let state = SavedState {
        partition_memory: parsed
            .partition_memory_map
            .iter()
            .filter_map(|r| match r {
                bootloader_fdt_parser::AddressRange::Memory(memory) => Some(MemoryEntry {
                    range: memory.range.range,
                    vnode: memory.range.vnode,
                    vtl_type: memory.vtl_usage,
                    igvm_type: memory.igvm_type.into(),
                }),
                bootloader_fdt_parser::AddressRange::Mmio(_) => None,
            })
            .collect(),
        partition_mmio: parsed
            .partition_memory_map
            .iter()
            .filter_map(|r| match r {
                bootloader_fdt_parser::AddressRange::Mmio(mmio) => Some(MmioEntry {
                    range: mmio.range,
                    vtl_type: match mmio.vtl {
                        bootloader_fdt_parser::Vtl::Vtl0 => MemoryVtlType::VTL0_MMIO,
                        bootloader_fdt_parser::Vtl::Vtl2 => MemoryVtlType::VTL2_MMIO,
                    },
                }),
                bootloader_fdt_parser::AddressRange::Memory(_) => None,
            })
            .collect(),
        cpus_with_mapped_interrupts_no_io,
        cpus_with_outstanding_io,
    };

    let protobuf = mesh_protobuf::encode(state);
    tracing::trace!(len = protobuf.len(), "persisted protobuf len");

    mapping
        .write_at(0, protobuf.as_bytes())
        .context("failed to write persisted state protobuf")?;

    tracing::trace!(
        header_region = ?parsed.vtl2_persisted_header,
        "writing persisted header"
    );

    let ranges = [parsed.vtl2_persisted_header];
    let mapping =
        Vtl2ParamsMap::new_writeable(&ranges).context("unable to map persisted header")?;

    let header = PersistedStateHeader {
        magic: PersistedStateHeader::MAGIC,
        protobuf_base: parsed.vtl2_persisted_protobuf_region.start(),
        protobuf_region_len: parsed.vtl2_persisted_protobuf_region.len(),
        protobuf_payload_len: protobuf.len() as u64,
        servicing_state_base: parsed.vtl2_persisted_servicing_state.start(),
        servicing_state_region_len: parsed.vtl2_persisted_servicing_state.len(),
        servicing_state_payload_len: 0,
    };

    mapping.write_at(0, header.as_bytes())?;

    Ok(())
}

/// Write servicing state into the persisted servicing state region so it can
/// survive a kexec restart without requiring the host to hold the state.
pub fn write_servicing_state_to_persisted(
    parsed: &ParsedBootDtInfo,
    state_buf: &[u8],
) -> anyhow::Result<()> {
    use loader_defs::shim::PersistedStateHeader;

    let region = parsed.vtl2_persisted_servicing_state;
    anyhow::ensure!(
        state_buf.len() as u64 <= region.len(),
        "servicing state ({} bytes) exceeds persisted region ({} bytes)",
        state_buf.len(),
        region.len(),
    );

    tracing::debug!(
        CVM_ALLOWED,
        region = ?region,
        payload_len = state_buf.len(),
        "writing servicing state to persisted region"
    );

    // Write the servicing state payload.
    let ranges = [region];
    let mapping = Vtl2ParamsMap::new_writeable(&ranges)
        .context("failed to map persisted servicing state region")?;
    mapping
        .write_at(0, state_buf)
        .context("failed to write servicing state")?;

    // Update the header with the servicing state location and size.
    let header_ranges = [parsed.vtl2_persisted_header];
    let header_mapping =
        Vtl2ParamsMap::new_writeable(&header_ranges).context("unable to map persisted header")?;

    let mut header: PersistedStateHeader = header_mapping
        .read_plain(0)
        .context("failed to read persisted state header")?;

    header.servicing_state_base = region.start();
    header.servicing_state_region_len = region.len();
    header.servicing_state_payload_len = state_buf.len() as u64;

    header_mapping.write_at(0, header.as_bytes())?;

    tracing::debug!(
        CVM_ALLOWED,
        "persisted servicing state written successfully"
    );

    Ok(())
}

/// Write `data` to reserved VTL2 memory that the kernel does not manage.
pub fn write_reserved_vtl2_memory(gpa: u64, data: &[u8]) -> anyhow::Result<()> {
    let start = gpa & !(HV_PAGE_SIZE - 1);
    let end = (gpa + data.len() as u64).next_multiple_of(HV_PAGE_SIZE);
    let ranges = [MemoryRange::new(start..end)];
    Vtl2ParamsMap::new_writeable(&ranges)
        .context("failed to map reserved VTL2 memory")?
        .write_at((gpa - start) as usize, data)
}

/// Identifies the kexec reboot reference time stored after the servicing state.
const KEXEC_TRIGGER_MAGIC: u64 = u64::from_le_bytes(*b"OHCLKXTR");

/// Region offsets of the `[magic, reference_time]` kexec trigger record.
fn kexec_trigger_range(payload_len: u64) -> std::ops::Range<u64> {
    let start = payload_len.next_multiple_of(8);
    start..start + 16
}

/// Store `now()`, sampled after mapping, after a persisted servicing state of
/// `payload_len` bytes.
pub fn write_kexec_trigger_time(
    parsed: &ParsedBootDtInfo,
    payload_len: usize,
    now: impl FnOnce() -> u64,
) -> anyhow::Result<()> {
    let region = parsed.vtl2_persisted_servicing_state;
    let trigger = kexec_trigger_range(payload_len as u64);
    anyhow::ensure!(
        trigger.end <= region.len(),
        "no room for the kexec trigger time"
    );
    let ranges = [region];
    let mapping = Vtl2ParamsMap::new_writeable(&ranges)
        .context("failed to map persisted servicing state region")?;
    mapping.write_at(
        trigger.start as usize,
        [KEXEC_TRIGGER_MAGIC, now()].as_bytes(),
    )
}

/// Identifies the host-servicing ack reference time (INSTRUMENTATION only).
const HOST_ACK_MAGIC: u64 = u64::from_le_bytes(*b"OHCLHACK");

/// The page holding the host ack record: the start of the persisted servicing
/// state region, which host servicing leaves unused.
fn host_ack_page(parsed: &ParsedBootDtInfo) -> anyhow::Result<MemoryRange> {
    let region = parsed.vtl2_persisted_servicing_state;
    anyhow::ensure!(
        region.start().is_multiple_of(HV_PAGE_SIZE) && region.len() >= HV_PAGE_SIZE,
        "no room for the host ack time"
    );
    Ok(MemoryRange::new(
        region.start()..region.start() + HV_PAGE_SIZE,
    ))
}

/// Records when the host acknowledged the saved state during host-driven
/// servicing (INSTRUMENTATION only).
///
/// The `[magic, reference_time]` record lives at the start of the persisted
/// servicing state region, which the host does not overwrite. The host
/// restarts VTL2 right after the ack, so the record is mapped and cleared
/// before the save, and [`Self::record`] only writes 16 bytes.
pub struct HostAckRecorder(SparseMapping);

impl HostAckRecorder {
    pub fn new(parsed: &ParsedBootDtInfo) -> anyhow::Result<Self> {
        let page = host_ack_page(parsed)?;
        let mapping = SparseMapping::new(page.len() as usize)
            .context("failed to create a sparse mapping for the host ack time")?;
        let dev_mem = fs_err::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/mem")?;
        mapping
            .map_file(0, page.len() as usize, dev_mem.file(), page.start(), true)
            .context("failed to map the host ack time")?;
        mapping.write_at(0, [0u64; 2].as_bytes())?;
        Ok(Self(mapping))
    }

    /// Store `time`. The magic is written last, so a restart in between
    /// leaves no record rather than a torn one.
    pub fn record(&self, time: u64) {
        let _ = self.0.write_at(8, time.as_bytes());
        let _ = self.0.write_at(0, HOST_ACK_MAGIC.as_bytes());
    }
}

/// Read and clear the host ack time left by a host-servicing predecessor
/// (INSTRUMENTATION only).
pub fn take_host_ack_time(parsed: &ParsedBootDtInfo) -> anyhow::Result<Option<u64>> {
    let ranges = [host_ack_page(parsed)?];
    let mapping = Vtl2ParamsMap::new_writeable(&ranges)
        .context("failed to map persisted servicing state region")?;
    let [magic, time]: [u64; 2] = mapping
        .read_plain(0)
        .context("failed to read the host ack time")?;
    if magic != HOST_ACK_MAGIC {
        return Ok(None);
    }
    mapping.write_at(0, [0u64; 2].as_bytes())?;
    Ok(Some(time))
}

/// Servicing state left in persisted memory by a kexec predecessor.
pub struct PersistedServicingState {
    pub state: Vec<u8>,
    /// Reference time when the predecessor requested the kexec reboot.
    pub kexec_trigger_time: Option<u64>,
    /// Time spent reading the state, for blackout analysis.
    pub timings: PersistedReadTimings,
}

/// Durations of the steps that read persisted servicing state.
#[derive(Debug, Default)]
pub struct PersistedReadTimings {
    /// Mapping and validating the header.
    pub header: std::time::Duration,
    /// Mapping the servicing state region.
    pub map: std::time::Duration,
    /// Copying the payload and trigger time out of the region.
    pub copy: std::time::Duration,
}

/// Read servicing state from the persisted servicing state region after a kexec
/// restart. Returns `None` if no servicing state is stored.
pub fn read_servicing_state_from_persisted(
    parsed: &ParsedBootDtInfo,
) -> anyhow::Result<Option<PersistedServicingState>> {
    use loader_defs::shim::PersistedStateHeader;

    let mut timings = PersistedReadTimings::default();
    let start = std::time::Instant::now();
    let header_ranges = [parsed.vtl2_persisted_header];
    let header_mapping =
        Vtl2ParamsMap::new_writeable(&header_ranges).context("unable to map persisted header")?;

    let header: PersistedStateHeader = header_mapping
        .read_plain(0)
        .context("failed to read persisted state header")?;

    if header.magic != PersistedStateHeader::MAGIC {
        tracing::debug!(CVM_ALLOWED, "no valid persisted state header found");
        return Ok(None);
    }

    if header.servicing_state_payload_len == 0 || header.servicing_state_base == 0 {
        tracing::debug!(
            CVM_ALLOWED,
            "persisted header present but no servicing state stored"
        );
        return Ok(None);
    }

    anyhow::ensure!(
        header.servicing_state_payload_len <= header.servicing_state_region_len,
        "servicing state payload len {} exceeds region len {}",
        header.servicing_state_payload_len,
        header.servicing_state_region_len,
    );

    let region = parsed.vtl2_persisted_servicing_state;
    anyhow::ensure!(
        header.servicing_state_base == region.start()
            && header.servicing_state_region_len <= region.len(),
        "servicing state region in header does not match device tree"
    );

    tracing::debug!(
        CVM_ALLOWED,
        payload_len = header.servicing_state_payload_len,
        "reading servicing state from persisted region"
    );
    timings.header = start.elapsed();

    let start = std::time::Instant::now();
    let ranges = [region];
    let mapping = Vtl2ParamsMap::new_writeable(&ranges)
        .context("failed to map persisted servicing state region")?;
    timings.map = start.elapsed();

    let start = std::time::Instant::now();
    let mut buf = vec![0u8; header.servicing_state_payload_len as usize];
    mapping
        .read_at(0, &mut buf)
        .context("failed to read servicing state")?;

    let trigger = kexec_trigger_range(header.servicing_state_payload_len);
    let kexec_trigger_time = if trigger.end <= region.len() {
        let [magic, time]: [u64; 2] = mapping
            .read_plain(trigger.start as usize)
            .context("failed to read kexec trigger time")?;
        (magic == KEXEC_TRIGGER_MAGIC).then_some(time)
    } else {
        None
    };
    timings.copy = start.elapsed();

    Ok(Some(PersistedServicingState {
        state: buf,
        kexec_trigger_time,
        timings,
    }))
}

/// Persisted servicing state payload whose header was already invalidated.
pub struct PersistedStateToZero {
    region: MemoryRange,
    len: u64,
}

impl PersistedStateToZero {
    /// Zero the stale payload and kexec trigger record.
    pub fn zero(self) -> anyhow::Result<()> {
        if self.len == 0 {
            return Ok(());
        }
        let ranges = [self.region];
        Vtl2ParamsMap::new_writeable(&ranges)
            .context("failed to map persisted servicing state region")?
            .write_at(0, &vec![0u8; self.len as usize])
            .context("failed to zero servicing state region")?;
        tracing::debug!(CVM_ALLOWED, "zeroed persisted servicing state");
        Ok(())
    }
}

/// Invalidate the persisted state header so the servicing state cannot be
/// restored again. Zeroing the payload is left to the caller, so it can be
/// done outside the servicing blackout.
pub fn invalidate_persisted_servicing_state(
    parsed: &ParsedBootDtInfo,
) -> anyhow::Result<PersistedStateToZero> {
    use loader_defs::shim::PersistedStateHeader;

    let header_ranges = [parsed.vtl2_persisted_header];
    let header_mapping =
        Vtl2ParamsMap::new_writeable(&header_ranges).context("unable to map persisted header")?;
    let header: PersistedStateHeader = header_mapping
        .read_plain(0)
        .context("failed to read persisted state header")?;

    let cleared_header = PersistedStateHeader {
        servicing_state_base: 0,
        servicing_state_region_len: 0,
        servicing_state_payload_len: 0,
        ..header
    };
    header_mapping.write_at(0, cleared_header.as_bytes())?;
    tracing::debug!(CVM_ALLOWED, "invalidated persisted servicing state");

    let region = parsed.vtl2_persisted_servicing_state;
    let len = if header.servicing_state_payload_len <= region.len() {
        kexec_trigger_range(header.servicing_state_payload_len)
            .end
            .min(region.len())
    } else {
        0
    };
    Ok(PersistedStateToZero { region, len })
}

/// Clear servicing state after it has been decoded successfully.
pub fn clear_servicing_state_from_persisted(parsed: &ParsedBootDtInfo) -> anyhow::Result<()> {
    invalidate_persisted_servicing_state(parsed)?.zero()
}

/// The host device tree pages at their fixed offset in the VTL2 config region.
fn host_device_tree(config_ranges: &[MemoryRange]) -> MemoryRange {
    use loader_defs::paravisor::PARAVISOR_CONFIG_DEVICE_TREE_PAGE_INDEX;
    use loader_defs::paravisor::PARAVISOR_CONFIG_DEVICE_TREE_SIZE_PAGES;

    let start = config_ranges.first().map_or(0, |range| range.start())
        + PARAVISOR_CONFIG_DEVICE_TREE_PAGE_INDEX * HV_PAGE_SIZE;
    MemoryRange::new(start..start + PARAVISOR_CONFIG_DEVICE_TREE_SIZE_PAGES * HV_PAGE_SIZE)
}

/// Reads the VTL 2 parameters from the config region and VTL2 reserved region,
/// using the already parsed boot device tree.
pub fn read_vtl2_params(
    parsed_openhcl_boot: ParsedBootDtInfo,
) -> anyhow::Result<(RuntimeParameters, MeasuredVtl2Info)> {
    // Keep the host device tree if openhcl_boot kept it, so a kexec boot shim
    // can rebuild the boot environment from it as a host-driven restart would.
    let mapping = Vtl2ParamsMap::new(&parsed_openhcl_boot.config_ranges, true)
        .context("failed to map igvm parameters")?
        .keeping(host_device_tree(&parsed_openhcl_boot.config_ranges));

    // For the various ACPI tables, read the header to see how big the table
    // is, then read the exact table.

    let slit = {
        let table_header: acpi_spec::Header = mapping
            .read_plain((PARAVISOR_CONFIG_SLIT_PAGE_INDEX * HV_PAGE_SIZE) as usize)
            .context("failed to read slit header")?;
        tracing::trace!(?table_header, "Read SLIT ACPI header");

        if table_header.length.get() == 0 {
            None
        } else {
            let mut slit: Vec<u8> = vec![0; table_header.length.get() as usize];
            mapping
                .read_at(
                    (PARAVISOR_CONFIG_SLIT_PAGE_INDEX * HV_PAGE_SIZE) as usize,
                    slit.as_mut_slice(),
                )
                .context("failed to read slit")?;
            Some(slit)
        }
    };

    let pptt = {
        let table_header: acpi_spec::Header = mapping
            .read_plain((PARAVISOR_CONFIG_PPTT_PAGE_INDEX * HV_PAGE_SIZE) as usize)
            .context("failed to read pptt header")?;
        tracing::trace!(?table_header, "Read PPTT ACPI header");

        if table_header.length.get() == 0 {
            None
        } else {
            let mut pptt: Vec<u8> = vec![0; table_header.length.get() as usize];
            mapping
                .read_at(
                    (PARAVISOR_CONFIG_PPTT_PAGE_INDEX * HV_PAGE_SIZE) as usize,
                    pptt.as_mut_slice(),
                )
                .context("failed to read pptt")?;
            Some(pptt)
        }
    };

    // Read SNP specific information from the reserved region.
    let (cvm_cpuid_info, snp_secrets) = {
        if parsed_openhcl_boot.isolation == IsolationType::Snp {
            let ranges = &[parsed_openhcl_boot.vtl2_reserved_range];
            let reserved_mapping =
                Vtl2ParamsMap::new(ranges, false).context("failed to map vtl2 reserved region")?;

            let mut cpuid_pages: Vec<u8> =
                vec![0; (PARAVISOR_RESERVED_VTL2_SNP_CPUID_SIZE_PAGES * HV_PAGE_SIZE) as usize];
            reserved_mapping
                .read_at(
                    (PARAVISOR_RESERVED_VTL2_SNP_CPUID_PAGE_INDEX * HV_PAGE_SIZE) as usize,
                    cpuid_pages.as_mut_slice(),
                )
                .context("failed to read cpuid pages")?;
            let mut secrets =
                vec![0; (PARAVISOR_RESERVED_VTL2_SNP_SECRETS_SIZE_PAGES * HV_PAGE_SIZE) as usize];
            reserved_mapping
                .read_at(
                    (PARAVISOR_RESERVED_VTL2_SNP_SECRETS_PAGE_INDEX * HV_PAGE_SIZE) as usize,
                    secrets.as_mut_slice(),
                )
                .context("failed to read secrets page")?;

            (Some(cpuid_pages), Some(secrets))
        } else {
            (None, None)
        }
    };

    // Read bootshim logs.
    let (bootshim_logs, bootshim_log_dropped) = {
        let range = *parsed_openhcl_boot
            .partition_memory_map
            .iter()
            .find(|range| range.vtl_usage() == MemoryVtlType::VTL2_BOOTSHIM_LOG_BUFFER)
            .context("no bootshim log buffer found")?
            .range();
        let ranges = &[range];
        let mapping =
            Vtl2ParamsMap::new(ranges, false).context("failed to map bootshim log buffer")?;

        let mut raw = vec![0; range.len() as usize];
        mapping
            .read_at(0, raw.as_mut_slice())
            .context("unable to read raw bootshim logs")?;

        let buf = StringBuffer::from_existing(raw.as_mut_slice())
            .context("bootshim buffer contents invalid")?;

        let bootshim_log_dropped = buf.dropped_messages();
        if bootshim_log_dropped != 0 {
            tracing::warn!(
                CVM_ALLOWED,
                bootshim_log_dropped,
                "bootshim logger dropped messages"
            );
        }

        (
            buf.contents().lines().map(|s| s.to_string()).collect(),
            bootshim_log_dropped,
        )
    };

    for line in &bootshim_logs {
        tracing::info!(CVM_ALLOWED, line, "openhcl_boot log");
    }

    let accepted_regions = if parsed_openhcl_boot.isolation != IsolationType::None {
        parsed_openhcl_boot.accepted_ranges.clone()
    } else {
        Vec::new()
    };

    // The optional `ProductPolicy` payload is appended in-place
    // immediately after `ParavisorMeasuredVtl2Config`. Its byte
    // length lives in `product_policy_size`; 0 (including the
    // all-zero trailing bytes of pre-feature IGVMs) means absent.
    let measured_config = mapping
        .read_plain::<ParavisorMeasuredVtl2Config>(
            (PARAVISOR_MEASURED_VTL2_CONFIG_PAGE_INDEX * HV_PAGE_SIZE) as usize,
        )
        .context("failed to read measured vtl2 config")?;

    // After a kexec boot, the config pages have been zeroed by the previous
    // instance's Vtl2ParamsMap drop (zero_on_drop), so the magic field will
    // be 0. This is expected and we treat it as having no measured config.
    // Any other non-matching magic indicates corruption and should still panic.
    let kexec_servicing = crate::servicing::is_kexec_servicing_boot();
    let has_measured_config = if kexec_servicing && measured_config.magic == 0 {
        tracing::debug!(
            CVM_ALLOWED,
            "measured vtl2 config magic is zero (kexec boot), using defaults"
        );
        false
    } else {
        assert_eq!(measured_config.magic, ParavisorMeasuredVtl2Config::MAGIC);
        true
    };

    // The optional `ProductPolicy` payload is only read when the
    // `product_policy` feature is enabled; otherwise it is ignored.
    #[cfg(feature = "product_policy")]
    let product_policy = {
        let size = measured_config.product_policy_size as usize;
        if !has_measured_config || size == 0 {
            product_policy::MeasuredProductPolicy::new(None)
        } else {
            // Defence-in-depth: the IGVM importer caps this at build
            // time; reject anything larger rather than reading past
            // the reserved region.
            if size > PRODUCT_POLICY_MAX_SIZE_BYTES {
                anyhow::bail!(
                    "product policy size {size} exceeds maximum {}",
                    PRODUCT_POLICY_MAX_SIZE_BYTES
                );
            }
            let off = (PARAVISOR_MEASURED_VTL2_CONFIG_PAGE_INDEX * HV_PAGE_SIZE) as usize
                + PRODUCT_POLICY_INLINE_OFFSET;
            let mut buf = vec![0u8; size];
            mapping
                .read_at(off, buf.as_mut_slice())
                .context("failed to read product policy bytes")?;

            crate::measured_product_policy::decode(&buf, size)?
        }
    };

    // Product policy support is not compiled in; the measured config must
    // not carry one.
    #[cfg(not(feature = "product_policy"))]
    assert_eq!(
        measured_config.product_policy_size, 0,
        "measured config carries a product policy but the product_policy feature is not enabled"
    );

    drop(mapping);

    let vtom_offset_bit = if !has_measured_config || measured_config.vtom_offset_bit == 0 {
        None
    } else {
        Some(measured_config.vtom_offset_bit)
    };

    let runtime_params = RuntimeParameters {
        parsed_openhcl_boot,
        slit,
        pptt,
        cvm_cpuid_info,
        snp_secrets,
        bootshim_logs,
        bootshim_log_dropped,
    };

    let measured_vtl2_info = MeasuredVtl2Info {
        accepted_regions,
        vtom_offset_bit,
        #[cfg(feature = "product_policy")]
        measured_product_policy: product_policy,
    };

    Ok((runtime_params, measured_vtl2_info))
}

mod inspect_helpers {
    use super::*;

    pub(super) fn accepted_regions(regions: &[MemoryRange]) -> impl Inspect + '_ {
        inspect::iter_by_key(
            regions
                .iter()
                .map(|region| (region, inspect::AsDebug(region))), // TODO ??
        )
    }
}
