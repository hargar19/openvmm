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
use loader_defs::paravisor::PARAVISOR_MEASURED_VTL2_CONFIG_SIZE_PAGES;
use loader_defs::paravisor::PARAVISOR_RESERVED_VTL2_SNP_CPUID_PAGE_INDEX;
use loader_defs::paravisor::PARAVISOR_RESERVED_VTL2_SNP_CPUID_SIZE_PAGES;
use loader_defs::paravisor::PARAVISOR_RESERVED_VTL2_SNP_SECRETS_PAGE_INDEX;
use loader_defs::paravisor::PARAVISOR_RESERVED_VTL2_SNP_SECRETS_SIZE_PAGES;
use loader_defs::paravisor::PARAVISOR_UNMEASURED_VTL2_CONFIG_REGION_BASE_INDEX;
use loader_defs::paravisor::PARAVISOR_UNMEASURED_VTL2_CONFIG_REGION_PAGE_COUNT_MAX;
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

mod kexec_state;

pub use kexec_state::KexecStateStorage;
pub use kexec_state::POST_SHUTDOWN_HEADROOM;
pub use kexec_state::PersistedStateToZero;
pub use kexec_state::clear_servicing_state_from_persisted;
pub use kexec_state::invalidate_persisted_servicing_state;
pub use kexec_state::read_servicing_state_from_persisted;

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
    fn keeping(mut self, keep: Option<MemoryRange>) -> Self {
        self.keep = keep;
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
    };

    mapping.write_at(0, header.as_bytes())?;

    Ok(())
}

/// Checks that the `topology_len` byte topology protobuf at the start of
/// `protobuf_region` ends below `area`.
fn check_topology_below_area(
    protobuf_region: MemoryRange,
    area: MemoryRange,
    topology_len: u64,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        protobuf_region.start().saturating_add(topology_len) <= area.start(),
        "topology protobuf ({topology_len:#x} bytes) overlaps the kexec servicing area {area}"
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

/// Identifies the host-servicing ack reference time (INSTRUMENTATION only).
const HOST_ACK_MAGIC: u64 = u64::from_le_bytes(*b"OHCLHACK");

/// The page holding the host ack record: the start of the kexec servicing
/// area, which holds no kexec state during host servicing.
fn host_ack_page(parsed: &ParsedBootDtInfo) -> anyhow::Result<MemoryRange> {
    let area = parsed.vtl2_persisted_servicing_state;
    anyhow::ensure!(
        area.start().is_multiple_of(HV_PAGE_SIZE) && area.len() >= HV_PAGE_SIZE,
        "no room for the host ack time"
    );
    Ok(MemoryRange::new(area.start()..area.start() + HV_PAGE_SIZE))
}

/// Maps `page` of physical memory through `/dev/mem`.
fn map_dev_mem_page(
    dev_mem: &fs_err::File,
    page: MemoryRange,
    writeable: bool,
) -> anyhow::Result<SparseMapping> {
    let mapping = SparseMapping::new(page.len() as usize)
        .context("failed to create a sparse mapping for a persisted state page")?;
    mapping
        .map_file(
            0,
            page.len() as usize,
            dev_mem.file(),
            page.start(),
            writeable,
        )
        .context("failed to map a persisted state page")?;
    Ok(mapping)
}

/// Records when the host acknowledged the saved state during host-driven
/// servicing (INSTRUMENTATION only).
///
/// The `[magic, reference_time]` record lives at the start of the kexec
/// servicing area, which the host does not overwrite. That area is the upper
/// half of the topology protobuf range, so the record is skipped if this
/// save's topology protobuf reaches it. The host restarts VTL2 right after
/// the ack, so the pages are mapped before the save, and [`Self::record`]
/// only reads the header and writes 16 bytes.
pub struct HostAckRecorder {
    ack: SparseMapping,
    header: SparseMapping,
    protobuf_region: MemoryRange,
    area: MemoryRange,
}

impl HostAckRecorder {
    pub fn new(parsed: &ParsedBootDtInfo) -> anyhow::Result<Self> {
        let dev_mem = fs_err::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/mem")?;
        let ack = map_dev_mem_page(&dev_mem, host_ack_page(parsed)?, true)?;
        let header = map_dev_mem_page(&dev_mem, parsed.vtl2_persisted_header, false)?;
        // Clear only a stale ack record; anything else may be topology.
        let [magic, _]: [u64; 2] = ack.read_plain(0)?;
        if magic == HOST_ACK_MAGIC {
            ack.write_at(0, [0u64; 2].as_bytes())?;
        }
        Ok(Self {
            ack,
            header,
            protobuf_region: parsed.vtl2_persisted_protobuf_region,
            area: parsed.vtl2_persisted_servicing_state,
        })
    }

    /// Store `time`, unless the topology protobuf this save wrote reaches the
    /// record. The magic is written last, so a restart in between leaves no
    /// record rather than a torn one.
    pub fn record(&self, time: u64) {
        use loader_defs::shim::PersistedStateHeader;

        let topology_fits = self
            .header
            .read_plain::<PersistedStateHeader>(0)
            .is_ok_and(|header| {
                header.magic == PersistedStateHeader::MAGIC
                    && check_topology_below_area(
                        self.protobuf_region,
                        self.area,
                        header.protobuf_payload_len,
                    )
                    .is_ok()
            });
        if !topology_fits {
            return;
        }
        let _ = self.ack.write_at(8, time.as_bytes());
        let _ = self.ack.write_at(0, HOST_ACK_MAGIC.as_bytes());
    }
}

/// Read and clear the host ack time left by a host-servicing predecessor
/// (INSTRUMENTATION only).
pub fn take_host_ack_time(parsed: &ParsedBootDtInfo) -> anyhow::Result<Option<u64>> {
    let ranges = [host_ack_page(parsed)?];
    let mapping = Vtl2ParamsMap::new_writeable(&ranges)
        .context("failed to map persisted servicing state area")?;
    let [magic, time]: [u64; 2] = mapping
        .read_plain(0)
        .context("failed to read the host ack time")?;
    if magic != HOST_ACK_MAGIC {
        return Ok(None);
    }
    mapping.write_at(0, [0u64; 2].as_bytes())?;
    Ok(Some(time))
}

/// The host-provided SLIT, PPTT and device tree pages at the start of the
/// VTL2 config region, if openhcl_boot kept the device tree.
///
/// Kexec bypasses the host, which reloads these pages for a host-driven
/// restart, so they stay in place for the kexec boot shim and the next
/// instance.
fn host_config_to_keep(config_ranges: &[MemoryRange]) -> Option<MemoryRange> {
    use loader_defs::paravisor::PARAVISOR_CONFIG_DEVICE_TREE_PAGE_INDEX;
    use loader_defs::paravisor::PARAVISOR_CONFIG_DEVICE_TREE_SIZE_PAGES;

    const HOST_CONFIG_END: u64 = PARAVISOR_UNMEASURED_VTL2_CONFIG_REGION_BASE_INDEX
        + PARAVISOR_UNMEASURED_VTL2_CONFIG_REGION_PAGE_COUNT_MAX;
    // The device tree ends the host-provided pages, so they are all present
    // exactly when openhcl_boot kept it.
    const _: () = assert!(
        PARAVISOR_CONFIG_DEVICE_TREE_PAGE_INDEX + PARAVISOR_CONFIG_DEVICE_TREE_SIZE_PAGES
            == HOST_CONFIG_END
    );

    let base = config_ranges.first()?.start();
    let host_config = MemoryRange::try_new(
        base + PARAVISOR_UNMEASURED_VTL2_CONFIG_REGION_BASE_INDEX * HV_PAGE_SIZE
            ..base + HOST_CONFIG_END * HV_PAGE_SIZE,
    )
    .ok()?;
    config_ranges
        .iter()
        .any(|range| range.contains(&host_config))
        .then_some(host_config)
}

/// The measured VTL2 config pages, at the offset [`read_vtl2_params`] reads
/// them from.
fn measured_config_pages(config_ranges: &[MemoryRange]) -> anyhow::Result<MemoryRange> {
    let start = config_ranges
        .first()
        .context("no VTL2 config region")?
        .start()
        + PARAVISOR_MEASURED_VTL2_CONFIG_PAGE_INDEX * HV_PAGE_SIZE;
    let pages = MemoryRange::try_new(
        start..start + PARAVISOR_MEASURED_VTL2_CONFIG_SIZE_PAGES * HV_PAGE_SIZE,
    )
    .context("invalid measured config range")?;
    anyhow::ensure!(
        config_ranges.iter().any(|range| range.contains(&pages)),
        "VTL2 config region does not contain the measured config pages {pages}"
    );
    Ok(pages)
}

/// Writes an incoming image's measured VTL2 config where the next instance
/// reads it.
///
/// Host-driven servicing reloads it from the incoming IGVM; kexec bypasses
/// the host, so the outgoing instance writes it instead.
pub fn write_measured_config(config_ranges: &[MemoryRange], config: &[u8]) -> anyhow::Result<()> {
    let pages = measured_config_pages(config_ranges)?;
    anyhow::ensure!(
        config.len() as u64 == pages.len(),
        "measured config is {:#x} bytes, expected {:#x}",
        config.len(),
        pages.len()
    );
    let ranges = [pages];
    Vtl2ParamsMap::new_writeable(&ranges)
        .context("failed to map measured config pages")?
        .write_at(0, config)
}

/// Reads the VTL 2 parameters from the config region and VTL2 reserved region,
/// using the already parsed boot device tree.
pub fn read_vtl2_params(
    parsed_openhcl_boot: ParsedBootDtInfo,
) -> anyhow::Result<(RuntimeParameters, MeasuredVtl2Info)> {
    // Keep the host-provided pages if openhcl_boot kept the device tree, so a
    // kexec boot shim and the next instance can read them as after a
    // host-driven restart.
    let mapping = Vtl2ParamsMap::new(&parsed_openhcl_boot.config_ranges, true)
        .context("failed to map igvm parameters")?
        .keeping(host_config_to_keep(&parsed_openhcl_boot.config_ranges));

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

    // The outgoing instance writes the incoming image's measured config
    // before a kexec. One that predates this leaves the zeroed page, so fall
    // back to defaults. Any other non-matching magic indicates corruption and
    // should still panic.
    let kexec_servicing = crate::servicing::is_kexec_servicing_boot();
    let has_measured_config = if kexec_servicing && measured_config.magic == 0 {
        tracing::warn!(
            CVM_ALLOWED,
            "measured vtl2 config is missing after kexec, using defaults"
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

#[cfg(test)]
mod tests {
    use super::host_config_to_keep;
    use super::measured_config_pages;
    use hvdef::HV_PAGE_SIZE;
    use loader_defs::paravisor::PARAVISOR_CONFIG_DEVICE_TREE_PAGE_INDEX;
    use loader_defs::paravisor::PARAVISOR_CONFIG_DEVICE_TREE_SIZE_PAGES;
    use loader_defs::paravisor::PARAVISOR_MEASURED_VTL2_CONFIG_PAGE_INDEX;
    use loader_defs::paravisor::PARAVISOR_MEASURED_VTL2_CONFIG_SIZE_PAGES;
    use memory_range::MemoryRange;
    use test_with_tracing::test;

    const BASE: u64 = 0xa00_0000;
    const CONFIG: MemoryRange = MemoryRange::new(BASE..BASE + 0x16_9000);
    const DEVICE_TREE: MemoryRange = MemoryRange::new(
        BASE + PARAVISOR_CONFIG_DEVICE_TREE_PAGE_INDEX * HV_PAGE_SIZE
            ..BASE
                + (PARAVISOR_CONFIG_DEVICE_TREE_PAGE_INDEX
                    + PARAVISOR_CONFIG_DEVICE_TREE_SIZE_PAGES)
                    * HV_PAGE_SIZE,
    );

    #[test]
    fn host_config_is_kept_with_the_device_tree() {
        assert_eq!(
            host_config_to_keep(&[CONFIG]),
            Some(MemoryRange::new(BASE..DEVICE_TREE.end()))
        );
    }

    #[test]
    fn host_config_is_zeroed_when_the_device_tree_is_reclaimed() {
        let ranges: Vec<_> = memory_range::subtract_ranges([CONFIG], [DEVICE_TREE]).collect();
        assert_eq!(host_config_to_keep(&ranges), None);
        assert_eq!(host_config_to_keep(&[]), None);
    }

    #[test]
    fn measured_config_is_written_where_it_is_read() {
        let start = BASE + PARAVISOR_MEASURED_VTL2_CONFIG_PAGE_INDEX * HV_PAGE_SIZE;
        assert_eq!(
            measured_config_pages(&[CONFIG]).unwrap(),
            MemoryRange::new(
                start..start + PARAVISOR_MEASURED_VTL2_CONFIG_SIZE_PAGES * HV_PAGE_SIZE
            )
        );
        assert!(measured_config_pages(&[MemoryRange::new(BASE..start)]).is_err());
        assert!(measured_config_pages(&[]).is_err());
    }
}
