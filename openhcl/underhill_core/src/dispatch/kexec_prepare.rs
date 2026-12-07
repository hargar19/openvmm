// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Extract matching kexec components from a servicing IGVM and stage supported payloads.

mod composite;
mod sidecar_plan;
mod staging_memory;

use crate::nvme_manager::save_restore_helpers::VPInterruptState;
use anyhow::Context;
use bootloader_fdt_parser::ParsedBootDtInfo;
use guest_emulation_transport::api::MAX_SERVICING_IGVM_SIZE;
use igvm::IgvmDirectiveHeader;
use igvm::IgvmFile;
use igvm::IsolationType;
use igvm_defs::IGVM_FIXED_HEADER;
use igvm_defs::IGVM_FIXED_HEADER_V2;
use igvm_defs::IGVM_VHS_PAGE_DATA;
use igvm_defs::IGVM_VHS_PAGE_TABLE_RELOCATION;
use igvm_defs::IGVM_VHS_PARAMETER_AREA;
use igvm_defs::IGVM_VHS_RELOCATABLE_REGION;
use igvm_defs::IGVM_VHS_SUPPORTED_PLATFORM;
use igvm_defs::IGVM_VHS_VARIABLE_HEADER;
use igvm_defs::IGVM_VHS_VP_CONTEXT;
use igvm_defs::IgvmArchitecture;
use igvm_defs::IgvmPageDataFlags;
use igvm_defs::IgvmPageDataType;
use igvm_defs::IgvmPlatformType;
use igvm_defs::IgvmVariableHeaderType;
use igvm_defs::VbsVpContextHeader;
use igvm_defs::VbsVpContextRegister;
use loader_defs::kexec::KexecBootRecord;
use loader_defs::kexec::PhysicalRange;
use loader_defs::kexec::SidecarPlan;
use loader_defs::kexec::SidecarRecord;
use loader_defs::paravisor::CommandLinePolicy;
use loader_defs::paravisor::KexecPayloadDescriptor;
use loader_defs::paravisor::KexecPayloadDescriptorV2;
use loader_defs::paravisor::KexecPayloadDescriptorV3;
use loader_defs::paravisor::KexecPayloadDescriptorV4;
use loader_defs::paravisor::PARAVISOR_CONFIG_DEVICE_TREE_PAGE_INDEX;
use loader_defs::paravisor::PARAVISOR_CONFIG_DEVICE_TREE_SIZE_PAGES;
use loader_defs::paravisor::PARAVISOR_MEASURED_VTL2_CONFIG_SIZE_PAGES;
use loader_defs::paravisor::ParavisorCommandLine;
use loader_defs::paravisor::ParavisorMeasuredVtl2Config;
use loader_defs::paravisor::kexec_payload_descriptor_offset;
use loader_defs::paravisor::kexec_payload_descriptor_offset_for_version;
use loader_defs::shim::MemoryVtlType;
use loader_defs::shim::ShimParamsRaw;
use memory_range::MemoryRange;
use object::LittleEndian;
use object::read::elf::FileHeader;
use std::collections::TryReserveError;
use std::fs::File;
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use zerocopy::FromBytes;
use zerocopy::Immutable;
use zerocopy::KnownLayout;

const PAGE_SIZE: usize = igvm_defs::PAGE_SIZE_4K as usize;
const CONFIG_SIZE: u64 = PARAVISOR_MEASURED_VTL2_CONFIG_SIZE_PAGES * igvm_defs::PAGE_SIZE_4K;

#[derive(Debug, thiserror::Error)]
enum ExtractError {
    #[error("malformed IGVM: {0}")]
    MalformedIgvm(&'static str),
    #[error(
        "servicing requires a single x64 VSM platform with highest VTL 2 and no shared boundary"
    )]
    UnsupportedPlatform,
    #[error("IGVM or expanded payload exceeds the servicing size limit")]
    TooLarge,
    #[error("invalid IGVM")]
    Igvm(#[from] igvm::Error),
    #[error("failed to allocate servicing payload")]
    Allocation(#[from] TryReserveError),
    #[error("invalid or overflowing GPA range")]
    InvalidRange,
    #[error("duplicate page at GPA {0:#x}")]
    DuplicatePage(u64),
    #[error("missing page at GPA {0:#x}")]
    MissingPage(u64),
    #[error("page at GPA {0:#x} is not normal private measured 4K data")]
    InvalidPage(u64),
    #[error("expected exactly one measured VTL2 config")]
    ConfigCount,
    #[error("invalid measured VTL2 config or product policy length")]
    InvalidConfig,
    #[error("missing or unsupported kexec payload descriptor")]
    InvalidDescriptor,
    #[error("kexec payload and measured config ranges overlap")]
    OverlappingPayloads,
    #[error("invalid ELF payload")]
    Elf(#[from] object::Error),
    #[error("kernel is not a supported little-endian x64 executable ELF with valid load segments")]
    InvalidKernel,
    #[error(
        "sidecar or bootstrap is not a supported little-endian x64 ELF with a file-backed executable entry point"
    )]
    InvalidSidecar,
    #[error("invalid static kernel command line")]
    InvalidCommandLine,
    #[error("initrd does not match the boot shim's size and CRC")]
    InitrdCrc,
}

/// Where the predecessor writes CPUs that must start in Linux, after save.
#[derive(Debug)]
pub(super) struct SidecarRecordTarget {
    pub gpa: u64,
    pub cpu_count: u32,
}

#[derive(Debug)]
pub(super) struct StagedKexec {
    pub sidecar_record: Option<SidecarRecordTarget>,
    /// INSTRUMENTATION: VTL2 free memory while staging.
    pub staging_memory: Option<crate::servicing::KexecStagingMemory>,
}

/// Stage the incoming IGVM's kernel, initrd and boot shim, then load them with
/// `kexec_file_load`.
///
/// Takes the IGVM by value so that it, and each extracted part, is freed as
/// soon as it has been staged. The kernel reads both staged files into its own
/// buffers while it loads them, which is when memory use peaks.
pub(super) fn prepare_kexec(
    igvm_data: Vec<u8>,
    sidecar_running: bool,
    boot_dt: &ParsedBootDtInfo,
) -> anyhow::Result<StagedKexec> {
    // INSTRUMENTATION: log VTL2 free memory while staging, including when
    // staging fails.
    let igvm_bytes = igvm_data.len() as u64;
    let mut memory = staging_memory::Sampler::start();
    let result = stage_and_load(igvm_data, sidecar_running, boot_dt, &mut memory);
    let report = memory.finish(igvm_bytes);
    report.log("this instance");
    let mut staged = result?;
    staged.staging_memory = Some(report);
    Ok(staged)
}

fn stage_and_load(
    igvm_data: Vec<u8>,
    sidecar_running: bool,
    boot_dt: &ParsedBootDtInfo,
    memory: &mut staging_memory::Sampler,
) -> anyhow::Result<StagedKexec> {
    let mut payload = extract_payload(&igvm_data).context("failed to extract servicing IGVM")?;
    drop(igvm_data);
    memory.enter(staging_memory::Phase::Stage);
    anyhow::ensure!(
        payload.command_line.is_some(),
        "incoming IGVM lacks the kexec boot shim inputs (requires descriptor V4)"
    );
    let sidecar = plan_sidecar()?;
    anyhow::ensure!(
        !sidecar_running || sidecar.is_some(),
        "cannot replace the active sidecar without reserved kexec sidecar regions"
    );
    let record = boot_record(boot_dt, sidecar.as_ref().map(|sidecar| &sidecar.regions))?;
    let plan = sidecar.as_ref().map(|sidecar| &*sidecar.plan);
    let kernel =
        stage_kernel(&payload, plan, &record).context("failed to stage servicing kernel")?;
    let initrd = std::mem::take(&mut payload.initrd);
    let measured_config = std::mem::take(&mut payload.measured_config);
    drop(payload);
    let initrd_file =
        stage_file(&initrd, "openhcl-kexec-initrd").context("failed to stage servicing initrd")?;
    drop(initrd);
    // The allocator keeps freed memory; return the extraction copies to the
    // kernel, which needs it for its own copies of the staged files.
    crate::collect_allocator();
    // Host servicing reloads the measured config from the incoming IGVM, so
    // write it while the VM still runs. Only the next boot reads it, and a
    // host-driven restart reloads it, so a cancelled kexec leaves nothing
    // stale in use.
    crate::loader::vtl2_config::write_measured_config(&boot_dt.config_ranges, &measured_config)
        .context("failed to write the incoming measured config")?;
    drop(measured_config);
    // The bootstrap builds the command line and device tree; kexec only
    // provides the boot parameters they are linked into.
    memory.enter(staging_memory::Phase::Load);
    kexec_sys::kexec_file_load(kernel.as_raw_fd(), initrd_file.as_raw_fd(), c"", 0)
        .context("kexec_file_load failed")?;
    memory.loaded();
    Ok(StagedKexec {
        sidecar_record: sidecar.map(|sidecar| SidecarRecordTarget {
            gpa: sidecar.record_gpa,
            cpu_count: sidecar.plan.cpu_count,
        }),
        staging_memory: None,
    })
}

/// Describe the running instance's VTL2 layout, which the kexec boot shim
/// must keep in place.
fn boot_record(
    boot_dt: &ParsedBootDtInfo,
    sidecar_regions: Option<&[Range<u64>; 2]>,
) -> anyhow::Result<KexecBootRecord> {
    let range = |range: MemoryRange| PhysicalRange {
        base: range.start(),
        size: range.len(),
    };
    let single = |typ: MemoryVtlType| {
        let mut ranges = boot_dt
            .partition_memory_map
            .iter()
            .filter(|entry| entry.vtl_usage() == typ)
            .map(|entry| *entry.range());
        let first = ranges.next();
        anyhow::ensure!(ranges.next().is_none(), "multiple {typ:?} ranges");
        Ok(first)
    };
    anyhow::ensure!(
        boot_dt.isolation == bootloader_fdt_parser::IsolationType::None,
        "kexec servicing requires a non-isolated VM"
    );
    let &[config] = boot_dt.config_ranges.as_slice() else {
        anyhow::bail!(
            "running instance released the host device tree; kexec requires a cold boot or host servicing with a boot shim that keeps it"
        );
    };
    let device_tree = MemoryRange::new(
        config.start() + PARAVISOR_CONFIG_DEVICE_TREE_PAGE_INDEX * hvdef::HV_PAGE_SIZE
            ..config.start()
                + (PARAVISOR_CONFIG_DEVICE_TREE_PAGE_INDEX
                    + PARAVISOR_CONFIG_DEVICE_TREE_SIZE_PAGES)
                    * hvdef::HV_PAGE_SIZE,
    );
    anyhow::ensure!(
        config.contains(&device_tree),
        "running instance released the host device tree; kexec requires a cold boot or host servicing with a boot shim that keeps it"
    );
    let log_buffer =
        single(MemoryVtlType::VTL2_BOOTSHIM_LOG_BUFFER)?.context("missing boot shim log buffer")?;
    let sidecar_image = single(MemoryVtlType::VTL2_SIDECAR_IMAGE)?;
    let reserved = (!boot_dt.vtl2_reserved_range.is_empty()).then_some(boot_dt.vtl2_reserved_range);
    let persisted = MemoryRange::try_new(
        boot_dt.vtl2_persisted_header.start()..boot_dt.vtl2_persisted_protobuf_region.end(),
    )
    .context("invalid persisted state range")?;
    let image = [
        Some(config),
        Some(log_buffer),
        Some(persisted),
        reserved,
        sidecar_image,
    ];
    let image = image.iter().flatten();
    let used = MemoryRange::new(
        image.clone().map(|range| range.start()).min().unwrap()
            ..image.map(|range| range.end()).max().unwrap(),
    );
    let (Some(first), Some(last)) = (boot_dt.vtl2_memory.first(), boot_dt.vtl2_memory.last())
    else {
        anyhow::bail!("no VTL2 memory");
    };
    let zero = PhysicalRange { base: 0, size: 0 };
    let record = KexecBootRecord {
        magic: KexecBootRecord::MAGIC,
        version: KexecBootRecord::VERSION,
        header_size: size_of::<KexecBootRecord>() as u32,
        parameter_region: range(config),
        vtl2_reserved_region: reserved.map_or(zero, range),
        log_buffer: range(log_buffer),
        sidecar_image: sidecar_image.map_or(zero, range),
        persisted_state: range(persisted),
        used: range(used),
        memory: range(MemoryRange::new(first.range.start()..last.range.end())),
        kexec_sidecar_regions: sidecar_regions.map_or([zero; 2], |regions| {
            regions.clone().map(|region| PhysicalRange {
                base: region.start,
                size: region.end - region.start,
            })
        }),
        reserved: [0; 2],
    };
    anyhow::ensure!(
        record.validate(),
        "invalid VTL2 layout for kexec: {record:x?}"
    );
    Ok(record)
}

/// Build the record of CPUs whose restored device interrupts require Linux.
pub(super) fn sidecar_record(
    target: &SidecarRecordTarget,
    interrupts: VPInterruptState,
) -> SidecarRecord {
    let mut record = SidecarRecord::new(target.cpu_count);
    for &cpu in interrupts
        .vps_with_outstanding_io
        .iter()
        .chain(&interrupts.vps_with_mapped_interrupts_no_io)
    {
        if !record.set_kernel_cpu(cpu) {
            tracing::warn!(cpu, "restored interrupt CPU is outside the sidecar plan");
        }
    }
    record
}

fn plan_sidecar() -> anyhow::Result<Option<sidecar_plan::SidecarStaging>> {
    let fdt = match std::fs::read("/sys/firmware/fdt") {
        Ok(fdt) => fdt,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).context("failed to read device tree"),
    };
    sidecar_plan::plan(&fdt).context("failed to plan kexec sidecar")
}

fn stage_file(data: &[u8], name: &str) -> anyhow::Result<File> {
    let file: File = sparse_mmap::alloc_shared_memory(data.len(), name)
        .context("failed to create kexec memfd")?
        .into();
    file.write_all_at(data, 0)
        .context("failed to write kexec memfd")?;
    Ok(file)
}

fn stage_kernel(
    payload: &Payload,
    plan: Option<&SidecarPlan>,
    record: &KexecBootRecord,
) -> anyhow::Result<File> {
    let (Some(sidecar), Some(bootstrap), Some(command_line)) =
        (&payload.sidecar, &payload.bootstrap, &payload.command_line)
    else {
        anyhow::bail!("incoming IGVM lacks the kexec boot shim (requires descriptor V4)");
    };
    composite::stage(
        &payload.kernel,
        sidecar,
        bootstrap,
        plan,
        record,
        command_line,
    )
}

fn read_header<T: FromBytes + Immutable + KnownLayout>(data: &[u8]) -> Result<T, ExtractError> {
    T::read_from_bytes(data).map_err(|_| ExtractError::MalformedIgvm("invalid header length"))
}

fn account_expansion(total: &mut usize, size: usize) -> Result<(), ExtractError> {
    *total = total
        .checked_add(size)
        .filter(|size| *size <= MAX_SERVICING_IGVM_SIZE)
        .ok_or(ExtractError::TooLarge)?;
    Ok(())
}

fn check_file_data(
    data: &[u8],
    data_start: usize,
    file_offset: u32,
    size: usize,
) -> Result<(), ExtractError> {
    if file_offset != 0 {
        let start = file_offset as usize;
        let end = start
            .checked_add(size)
            .ok_or(ExtractError::MalformedIgvm("file data range overflow"))?;
        if start < data_start || end > data.len() {
            return Err(ExtractError::MalformedIgvm(
                "file data outside data section",
            ));
        }
    }
    Ok(())
}

fn checked_end(base: u64, size: u64) -> Result<u64, ExtractError> {
    if size == 0 {
        return Err(ExtractError::InvalidRange);
    }
    base.checked_add(size).ok_or(ExtractError::InvalidRange)
}

fn preflight_igvm(data: &[u8]) -> Result<u32, ExtractError> {
    if data.len() > MAX_SERVICING_IGVM_SIZE {
        return Err(ExtractError::TooLarge);
    }
    let (fixed, _) = IGVM_FIXED_HEADER::read_from_prefix(data)
        .map_err(|_| ExtractError::MalformedIgvm("truncated fixed header"))?;
    if fixed.magic != igvm_defs::IGVM_MAGIC_VALUE || fixed.total_file_size as usize != data.len() {
        return Err(ExtractError::MalformedIgvm("invalid magic or total size"));
    }
    let fixed_size = match fixed.format_version {
        igvm_defs::IGVM_FORMAT_VERSION_1 => size_of::<IGVM_FIXED_HEADER>(),
        igvm_defs::IGVM_FORMAT_VERSION_2 => {
            let (v2, _) = IGVM_FIXED_HEADER_V2::read_from_prefix(data)
                .map_err(|_| ExtractError::MalformedIgvm("truncated v2 fixed header"))?;
            if v2.architecture != IgvmArchitecture::X64 || v2.page_size as usize != PAGE_SIZE {
                return Err(ExtractError::UnsupportedPlatform);
            }
            size_of::<IGVM_FIXED_HEADER_V2>()
        }
        _ => return Err(ExtractError::UnsupportedPlatform),
    };
    let variable_start = fixed.variable_header_offset as usize;
    let data_start = fixed
        .variable_header_offset
        .checked_add(fixed.variable_header_size)
        .ok_or(ExtractError::MalformedIgvm(
            "variable header range overflow",
        ))? as usize;
    if variable_start < fixed_size
        || !variable_start.is_multiple_of(8)
        || data_start >= data.len()
        || fixed.variable_header_size % 8 != 0
    {
        return Err(ExtractError::MalformedIgvm("invalid variable header range"));
    }
    let mut headers = data
        .get(variable_start..data_start)
        .ok_or(ExtractError::MalformedIgvm("invalid variable header range"))?;
    let mut platform_mask = None;
    let mut expanded = 0;
    while !headers.is_empty() {
        let (header, remaining) = IGVM_VHS_VARIABLE_HEADER::read_from_prefix(headers)
            .map_err(|_| ExtractError::MalformedIgvm("truncated variable header"))?;
        let length = header.length as usize;
        let aligned_length = length.checked_add(7).ok_or(ExtractError::MalformedIgvm(
            "variable header length overflow",
        ))? & !7;
        let body = remaining.get(..length).ok_or(ExtractError::MalformedIgvm(
            "truncated variable header body",
        ))?;
        headers = remaining
            .get(aligned_length..)
            .ok_or(ExtractError::MalformedIgvm(
                "truncated variable header padding",
            ))?;
        match header.typ {
            IgvmVariableHeaderType::IGVM_VHT_SUPPORTED_PLATFORM => {
                let platform: IGVM_VHS_SUPPORTED_PLATFORM = read_header(body)?;
                if platform_mask.is_some()
                    || platform.platform_type != IgvmPlatformType::VSM_ISOLATION
                    || platform.highest_vtl != 2
                    || platform.shared_gpa_boundary != 0
                    || platform.platform_version != igvm_defs::IGVM_VSM_ISOLATION_PLATFORM_VERSION
                    || platform.compatibility_mask.count_ones() != 1
                {
                    return Err(ExtractError::UnsupportedPlatform);
                }
                platform_mask = Some(platform.compatibility_mask);
            }
            IgvmVariableHeaderType::IGVM_VHT_PAGE_DATA => {
                let page: IGVM_VHS_PAGE_DATA = read_header(body)?;
                account_expansion(&mut expanded, PAGE_SIZE)?;
                check_file_data(data, data_start, page.file_offset, PAGE_SIZE)?;
            }
            IgvmVariableHeaderType::IGVM_VHT_PARAMETER_AREA => {
                let area: IGVM_VHS_PARAMETER_AREA = read_header(body)?;
                let size =
                    usize::try_from(area.number_of_bytes).map_err(|_| ExtractError::TooLarge)?;
                account_expansion(&mut expanded, size)?;
                check_file_data(data, data_start, area.file_offset, size)?;
            }
            IgvmVariableHeaderType::IGVM_VHT_VP_CONTEXT => {
                let context: IGVM_VHS_VP_CONTEXT = read_header(body)?;
                let start = context.file_offset as usize;
                if start < data_start || start >= data.len() || context.vp_index != 0 {
                    return Err(ExtractError::MalformedIgvm(
                        "invalid VP context offset or index",
                    ));
                }
                let (context_header, registers) =
                    VbsVpContextHeader::read_from_prefix(&data[start..])
                        .map_err(|_| ExtractError::MalformedIgvm("truncated VBS context"))?;
                let register_bytes = (context_header.register_count as usize)
                    .checked_mul(size_of::<VbsVpContextRegister>())
                    .ok_or(ExtractError::TooLarge)?;
                account_expansion(
                    &mut expanded,
                    register_bytes
                        .checked_mul(3)
                        .ok_or(ExtractError::TooLarge)?,
                )?;
                let registers = registers
                    .get(..register_bytes)
                    .ok_or(ExtractError::MalformedIgvm("truncated VBS registers"))?;
                let mut vtl = None;
                for register in registers.chunks_exact(size_of::<VbsVpContextRegister>()) {
                    let register: VbsVpContextRegister = read_header(register)?;
                    if register.vtl > 2 || vtl.is_some_and(|vtl| vtl != register.vtl) {
                        return Err(ExtractError::MalformedIgvm("inconsistent VBS register VTL"));
                    }
                    vtl = Some(register.vtl);
                }
                if vtl.is_none() {
                    return Err(ExtractError::MalformedIgvm("empty VBS context"));
                }
            }
            IgvmVariableHeaderType::IGVM_VHT_RELOCATABLE_REGION => {
                let region: IGVM_VHS_RELOCATABLE_REGION = read_header(body)?;
                if region.relocation_alignment == 0 {
                    return Err(ExtractError::MalformedIgvm("zero relocation alignment"));
                }
                checked_end(region.relocation_region_gpa, region.relocation_region_size)?;
            }
            IgvmVariableHeaderType::IGVM_VHT_PAGE_TABLE_RELOCATION_REGION => {
                let region: IGVM_VHS_PAGE_TABLE_RELOCATION = read_header(body)?;
                checked_end(region.gpa, region.size)?;
            }
            _ => {}
        }
    }
    platform_mask.ok_or(ExtractError::UnsupportedPlatform)
}

struct Page<'a> {
    gpa: u64,
    flags: IgvmPageDataFlags,
    data_type: IgvmPageDataType,
    data: &'a [u8],
}

#[derive(Debug)]
struct Payload {
    kernel: Vec<u8>,
    initrd: Vec<u8>,
    sidecar: Option<Vec<u8>>,
    bootstrap: Option<Vec<u8>>,
    /// The measured static command line page for the kexec boot shim.
    command_line: Option<Vec<u8>>,
    /// The measured VTL2 config pages, which the next instance reads.
    measured_config: Vec<u8>,
}

fn payload_range(base: u64, size: u64) -> Result<Range<u64>, ExtractError> {
    let end = checked_end(base, size)?;
    if !base.is_multiple_of(igvm_defs::PAGE_SIZE_4K) {
        return Err(ExtractError::InvalidRange);
    }
    if size > MAX_SERVICING_IGVM_SIZE as u64 {
        return Err(ExtractError::TooLarge);
    }
    Ok(base..end)
}

fn copy_range(pages: &[Page<'_>], range: &Range<u64>) -> Result<Vec<u8>, ExtractError> {
    let size = usize::try_from(range.end - range.start).map_err(|_| ExtractError::TooLarge)?;
    if size > MAX_SERVICING_IGVM_SIZE {
        return Err(ExtractError::TooLarge);
    }
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(size)?;
    bytes.resize(size, 0);
    let first_page = pages
        .binary_search_by_key(&range.start, |page| page.gpa)
        .map_err(|_| ExtractError::MissingPage(range.start))?;
    for (index, chunk) in bytes.chunks_mut(PAGE_SIZE).enumerate() {
        let gpa = range.start + (index * PAGE_SIZE) as u64;
        let page = pages
            .get(first_page + index)
            .filter(|page| page.gpa == gpa)
            .ok_or(ExtractError::MissingPage(gpa))?;
        if page.flags != IgvmPageDataFlags::new() || page.data_type != IgvmPageDataType::NORMAL {
            return Err(ExtractError::InvalidPage(gpa));
        }
        if !page.data.is_empty() {
            let data = page
                .data
                .get(..chunk.len())
                .ok_or(ExtractError::InvalidPage(gpa))?;
            chunk.copy_from_slice(data);
        }
    }
    Ok(bytes)
}

fn overlaps(first: &Range<u64>, second: &Range<u64>) -> bool {
    first.start < second.end && second.start < first.end
}

fn extract_payload(data: &[u8]) -> Result<Payload, ExtractError> {
    let platform_mask = preflight_igvm(data)?;
    let file = IgvmFile::new_from_binary(data, Some(IsolationType::Vbs))?;
    let mut pages = Vec::new();
    let page_count = file.directives().iter().filter(|directive| {
        matches!(directive, IgvmDirectiveHeader::PageData { compatibility_mask, .. } if compatibility_mask & platform_mask != 0)
    }).count();
    pages.try_reserve_exact(page_count)?;
    for directive in file.directives() {
        if let IgvmDirectiveHeader::PageData {
            gpa,
            compatibility_mask,
            flags,
            data_type,
            data,
        } = directive
        {
            if compatibility_mask & platform_mask == 0 {
                continue;
            }
            payload_range(*gpa, igvm_defs::PAGE_SIZE_4K)?;
            if !data.is_empty() && data.len() != PAGE_SIZE {
                return Err(ExtractError::InvalidPage(*gpa));
            }
            pages.push(Page {
                gpa: *gpa,
                flags: *flags,
                data_type: *data_type,
                data,
            });
        }
    }
    pages.sort_unstable_by_key(|page| page.gpa);
    for pair in pages.windows(2) {
        if pair[0].gpa == pair[1].gpa {
            return Err(ExtractError::DuplicatePage(pair[0].gpa));
        }
    }

    let mut config = None;
    for page in &pages {
        let Ok((header, _)) = ParavisorMeasuredVtl2Config::read_from_prefix(page.data) else {
            continue;
        };
        if header.magic != ParavisorMeasuredVtl2Config::MAGIC {
            continue;
        }
        if config.is_some() {
            return Err(ExtractError::ConfigCount);
        }
        if header.vtom_offset_bit != 0 || header.padding != [0; 7] || header.reserved != [0; 4] {
            return Err(ExtractError::InvalidConfig);
        }
        let offset = kexec_payload_descriptor_offset(header.product_policy_size)
            .ok_or(ExtractError::InvalidConfig)?;
        config = Some((
            payload_range(page.gpa, CONFIG_SIZE)?,
            offset,
            header.product_policy_size,
        ));
    }
    let (config_range, descriptor_offset, policy_size) = config.ok_or(ExtractError::ConfigCount)?;
    let config_bytes = copy_range(&pages, &config_range)?;
    let descriptor_data = config_bytes
        .get(descriptor_offset..)
        .ok_or(ExtractError::InvalidDescriptor)?;
    let (descriptor, _) = KexecPayloadDescriptor::read_from_prefix(descriptor_data)
        .map_err(|_| ExtractError::InvalidDescriptor)?;
    if descriptor.magic != KexecPayloadDescriptor::MAGIC || descriptor.reserved != 0 {
        return Err(ExtractError::InvalidDescriptor);
    }
    kexec_payload_descriptor_offset_for_version(policy_size, descriptor.version)
        .ok_or(ExtractError::InvalidDescriptor)?;
    let sidecar_range = match descriptor.version {
        KexecPayloadDescriptor::VERSION => None,
        KexecPayloadDescriptorV2::VERSION
        | KexecPayloadDescriptorV3::VERSION
        | KexecPayloadDescriptorV4::VERSION => {
            let (descriptor, _) = KexecPayloadDescriptorV2::read_from_prefix(descriptor_data)
                .map_err(|_| ExtractError::InvalidDescriptor)?;
            match (descriptor.sidecar_base, descriptor.sidecar_size) {
                (0, 0) => None,
                (0, _) | (_, 0) => return Err(ExtractError::InvalidDescriptor),
                (base, size) => Some(payload_range(base, size)?),
            }
        }
        _ => return Err(ExtractError::InvalidDescriptor),
    };
    let bootstrap_range = if matches!(
        descriptor.version,
        KexecPayloadDescriptorV3::VERSION | KexecPayloadDescriptorV4::VERSION
    ) {
        let (descriptor, _) = KexecPayloadDescriptorV3::read_from_prefix(descriptor_data)
            .map_err(|_| ExtractError::InvalidDescriptor)?;
        if sidecar_range.is_none() || descriptor.bootstrap_base == 0 {
            return Err(ExtractError::InvalidDescriptor);
        }
        Some(payload_range(
            descriptor.bootstrap_base,
            descriptor.bootstrap_size,
        )?)
    } else {
        None
    };
    let boot_page_ranges = if descriptor.version == KexecPayloadDescriptorV4::VERSION {
        let (descriptor, _) = KexecPayloadDescriptorV4::read_from_prefix(descriptor_data)
            .map_err(|_| ExtractError::InvalidDescriptor)?;
        let command_line = payload_range(descriptor.command_line_base, PAGE_SIZE as u64)?;
        let shim_params = payload_range(descriptor.shim_params_base, PAGE_SIZE as u64)?;
        if overlaps(&command_line, &shim_params) {
            return Err(ExtractError::OverlappingPayloads);
        }
        Some([command_line, shim_params])
    } else {
        None
    };
    let kernel_range = payload_range(descriptor.custom_binary_base, descriptor.custom_binary_size)?;
    let initrd_range = payload_range(descriptor.initrd_base, descriptor.initrd_size)?;
    if overlaps(&kernel_range, &initrd_range)
        || overlaps(&kernel_range, &config_range)
        || overlaps(&initrd_range, &config_range)
        || sidecar_range.as_ref().is_some_and(|sidecar| {
            [&kernel_range, &initrd_range, &config_range]
                .iter()
                .any(|range| overlaps(sidecar, range))
        })
        || bootstrap_range.as_ref().is_some_and(|bootstrap| {
            [&kernel_range, &initrd_range, &config_range]
                .into_iter()
                .chain(sidecar_range.as_ref())
                .any(|range| overlaps(bootstrap, range))
        })
        || boot_page_ranges.iter().flatten().any(|page| {
            [&kernel_range, &initrd_range, &config_range]
                .into_iter()
                .chain(sidecar_range.as_ref())
                .chain(bootstrap_range.as_ref())
                .any(|range| overlaps(page, range))
        })
    {
        return Err(ExtractError::OverlappingPayloads);
    }
    let mut total = config_bytes.len();
    account_expansion(
        &mut total,
        usize::try_from(descriptor.custom_binary_size).map_err(|_| ExtractError::TooLarge)?,
    )?;
    account_expansion(
        &mut total,
        usize::try_from(descriptor.initrd_size).map_err(|_| ExtractError::TooLarge)?,
    )?;
    for range in sidecar_range
        .iter()
        .chain(bootstrap_range.iter())
        .chain(boot_page_ranges.iter().flatten())
    {
        account_expansion(
            &mut total,
            usize::try_from(range.end - range.start).map_err(|_| ExtractError::TooLarge)?,
        )?;
    }
    let kernel = copy_range(&pages, &kernel_range)?;
    validate_kernel(&kernel)?;
    let initrd = copy_range(&pages, &initrd_range)?;
    let sidecar = sidecar_range
        .map(|range| {
            let bytes = copy_range(&pages, &range)?;
            validate_sidecar(&bytes)?;
            Ok::<_, ExtractError>(bytes)
        })
        .transpose()?;
    let bootstrap = bootstrap_range
        .map(|range| {
            let bytes = copy_range(&pages, &range)?;
            validate_sidecar(&bytes)?;
            Ok::<_, ExtractError>(bytes)
        })
        .transpose()?;
    let command_line = boot_page_ranges
        .map(|[command_line, shim_params]| {
            let command_line = copy_range(&pages, &command_line)?;
            validate_command_line(&command_line)?;
            let (shim_params, _) =
                ShimParamsRaw::read_from_prefix(copy_range(&pages, &shim_params)?.as_slice())
                    .map_err(|_| ExtractError::InvalidDescriptor)?;
            // The kexec boot shim does not see the IGVM initrd, so check it
            // here as the boot shim would, before the VM stops.
            if shim_params.initrd_size != initrd.len() as u64
                || crc32fast::hash(&initrd) != shim_params.initrd_crc
            {
                return Err(ExtractError::InitrdCrc);
            }
            Ok::<_, ExtractError>(command_line)
        })
        .transpose()?;
    Ok(Payload {
        kernel,
        initrd,
        sidecar,
        bootstrap,
        command_line,
        measured_config: config_bytes,
    })
}

/// Checks the static command line as the boot shim would read it.
fn validate_command_line(page: &[u8]) -> Result<(), ExtractError> {
    let command_line = ParavisorCommandLine::read_from_bytes(page)
        .map_err(|_| ExtractError::InvalidCommandLine)?;
    if !matches!(
        command_line.policy,
        CommandLinePolicy::STATIC | CommandLinePolicy::APPEND_CHOSEN
    ) || command_line.static_command_line_len as usize
        > loader_defs::paravisor::COMMAND_LINE_SIZE
        || command_line.command_line().is_none()
    {
        return Err(ExtractError::InvalidCommandLine);
    }
    Ok(())
}

fn validate_sidecar(data: &[u8]) -> Result<(), ExtractError> {
    let header = object::elf::FileHeader64::<LittleEndian>::parse(data)?;
    if !header.is_supported()
        || !header.is_little_endian()
        || !matches!(
            header.e_type.get(LittleEndian),
            object::elf::ET_EXEC | object::elf::ET_DYN
        )
        || header.e_machine.get(LittleEndian) != object::elf::EM_X86_64
    {
        return Err(ExtractError::InvalidSidecar);
    }
    let entry = header.e_entry.get(LittleEndian);
    let mut executable_entry = false;
    let mut expanded = 0;
    for program in header.program_headers(LittleEndian, data)? {
        if program.p_type.get(LittleEndian) != object::elf::PT_LOAD {
            continue;
        }
        let file_size = program.p_filesz.get(LittleEndian);
        let memory_size = program.p_memsz.get(LittleEndian);
        let virtual_address = program.p_vaddr.get(LittleEndian);
        let alignment = program.p_align.get(LittleEndian);
        if memory_size < file_size
            || program
                .p_offset
                .get(LittleEndian)
                .checked_add(file_size)
                .is_none_or(|end| end > data.len() as u64)
            || program
                .p_paddr
                .get(LittleEndian)
                .checked_add(memory_size)
                .is_none()
            || virtual_address.checked_add(memory_size).is_none()
            || (alignment > 1
                && (!alignment.is_power_of_two()
                    || virtual_address % alignment
                        != program.p_offset.get(LittleEndian) % alignment))
        {
            return Err(ExtractError::InvalidSidecar);
        }
        account_expansion(
            &mut expanded,
            usize::try_from(memory_size).map_err(|_| ExtractError::TooLarge)?,
        )?;
        executable_entry |= program.p_flags.get(LittleEndian) & object::elf::PF_X != 0
            && entry >= virtual_address
            && entry - virtual_address < file_size;
    }
    if !executable_entry {
        return Err(ExtractError::InvalidSidecar);
    }
    Ok(())
}

fn validate_kernel(data: &[u8]) -> Result<(), ExtractError> {
    let header = object::elf::FileHeader64::<LittleEndian>::parse(data)?;
    if !header.is_supported()
        || !header.is_little_endian()
        || header.e_type.get(LittleEndian) != object::elf::ET_EXEC
        || header.e_machine.get(LittleEndian) != object::elf::EM_X86_64
    {
        return Err(ExtractError::InvalidKernel);
    }
    let mut loadable = false;
    for program in header.program_headers(LittleEndian, data)? {
        if program.p_type.get(LittleEndian) != object::elf::PT_LOAD {
            continue;
        }
        let file_size = program.p_filesz.get(LittleEndian);
        let memory_size = program.p_memsz.get(LittleEndian);
        let end = program
            .p_offset
            .get(LittleEndian)
            .checked_add(file_size)
            .ok_or(ExtractError::InvalidKernel)?;
        if memory_size < file_size
            || end > data.len() as u64
            || program
                .p_paddr
                .get(LittleEndian)
                .checked_add(memory_size)
                .is_none()
            || program
                .p_vaddr
                .get(LittleEndian)
                .checked_add(memory_size)
                .is_none()
        {
            return Err(ExtractError::InvalidKernel);
        }
        loadable |= memory_size != 0;
    }
    if !loadable {
        return Err(ExtractError::InvalidKernel);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use igvm::Arch;
    use igvm::IgvmPlatformHeader;
    use igvm::IgvmRevision;
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    use test_with_tracing::test;
    use zerocopy::FromZeros;
    use zerocopy::IntoBytes;

    const CONFIG_GPA: u64 = 0x10000;
    const KERNEL_GPA: u64 = 0x20000;
    const INITRD_GPA: u64 = 0x30000;
    const SIDECAR_GPA: u64 = 0x40000;
    const BOOTSTRAP_GPA: u64 = 0x50000;
    const COMMAND_LINE_GPA: u64 = 0x60000;
    const SHIM_PARAMS_GPA: u64 = 0x61000;

    pub(super) fn record_fixture() -> KexecBootRecord {
        let range = |base, size| PhysicalRange { base, size };
        KexecBootRecord {
            magic: KexecBootRecord::MAGIC,
            version: KexecBootRecord::VERSION,
            header_size: size_of::<KexecBootRecord>() as u32,
            parameter_region: range(0xa00_0000, 0x16_9000),
            vtl2_reserved_region: range(0xb00_0000, 0x4000),
            log_buffer: range(0xb10_0000, 0x1000),
            sidecar_image: range(0x900_0000, 0x2_0000),
            persisted_state: range(0x800_0000, 0x4_0000),
            used: range(0x800_0000, 0x310_1000),
            memory: range(0x800_0000, 0x1000_0000),
            kexec_sidecar_regions: [range(0x1000_0000, 0x20_0000), range(0x1020_0000, 0x20_0000)],
            reserved: [0; 2],
        }
    }

    /// The running boot device tree matching [`record_fixture`].
    fn boot_dt_fixture() -> ParsedBootDtInfo {
        use bootloader_fdt_parser::AddressRange;
        use bootloader_fdt_parser::Memory;
        use vm_topology::memory::MemoryRangeWithNode;

        let memory = |start, end, vtl_usage| {
            AddressRange::Memory(Memory {
                range: MemoryRangeWithNode {
                    range: MemoryRange::new(start..end),
                    vnode: 0,
                },
                vtl_usage,
                igvm_type: igvm_defs::MemoryMapEntryType::VTL2_PROTECTABLE,
            })
        };
        ParsedBootDtInfo {
            cpus: Vec::new(),
            vtl0_alias_map: None,
            vtl2_memory: vec![MemoryRangeWithNode {
                range: MemoryRange::new(0x800_0000..0x1800_0000),
                vnode: 0,
            }],
            partition_memory_map: vec![
                memory(0x900_0000, 0x902_0000, MemoryVtlType::VTL2_SIDECAR_IMAGE),
                memory(
                    0xb10_0000,
                    0xb10_1000,
                    MemoryVtlType::VTL2_BOOTSHIM_LOG_BUFFER,
                ),
            ],
            vtl0_mmio: Vec::new(),
            config_ranges: vec![MemoryRange::new(0xa00_0000..0xa16_9000)],
            vtl2_reserved_range: MemoryRange::new(0xb00_0000..0xb00_4000),
            vtl2_persisted_header: MemoryRange::new(0x800_0000..0x800_1000),
            vtl2_persisted_protobuf_region: MemoryRange::new(0x800_1000..0x804_0000),
            vtl2_persisted_servicing_state: MemoryRange::new(0x802_0000..0x804_0000),
            accepted_ranges: Vec::new(),
            memory_allocation_mode: bootloader_fdt_parser::MemoryAllocationMode::Host,
            isolation: bootloader_fdt_parser::IsolationType::None,
            private_pool_ranges: Vec::new(),
            gic: None,
        }
    }

    pub(super) fn command_line_fixture() -> Vec<u8> {
        let mut command_line = ParavisorCommandLine::new_zeroed();
        command_line.policy = CommandLinePolicy::APPEND_CHOSEN;
        let text = b"OPENHCL_TEST=1";
        command_line.static_command_line[..text.len()].copy_from_slice(text);
        command_line.static_command_line_len = text.len() as u16;
        command_line.as_bytes().to_vec()
    }

    #[test]
    #[ignore = "requires OPENHCL_TEST_SERVICING_IGVM, OPENHCL_TEST_VMLINUX and OPENHCL_TEST_INITRD artifacts"]
    fn servicing_igvm_artifact_matches_inputs() {
        let read_artifact = |variable| {
            std::fs::read(std::env::var_os(variable).expect("artifact path must be set"))
                .expect("artifact must be readable")
        };
        let image = read_artifact("OPENHCL_TEST_SERVICING_IGVM");
        let payload =
            extract_payload(&image).expect("generated IGVM must be accepted for servicing");
        assert_eq!(payload.kernel, read_artifact("OPENHCL_TEST_VMLINUX"));
        assert_eq!(payload.initrd, read_artifact("OPENHCL_TEST_INITRD"));
        match std::env::var_os("OPENHCL_TEST_SIDECAR") {
            Some(path) => assert_eq!(
                payload.sidecar.as_deref(),
                Some(
                    std::fs::read(path)
                        .expect("sidecar artifact must be readable")
                        .as_slice()
                )
            ),
            None => assert!(
                payload.sidecar.is_none(),
                "set OPENHCL_TEST_SIDECAR for a sidecar payload"
            ),
        }
        match std::env::var_os("OPENHCL_TEST_BOOTSTRAP") {
            Some(path) => assert_eq!(
                payload.bootstrap.as_deref(),
                Some(
                    std::fs::read(path)
                        .expect("bootstrap artifact must be readable")
                        .as_slice()
                )
            ),
            None => assert!(
                payload.bootstrap.is_none(),
                "set OPENHCL_TEST_BOOTSTRAP for a bootstrap payload"
            ),
        }
        if payload.bootstrap.is_some() {
            let mut composite = stage_kernel(&payload, None, &record_fixture())
                .expect("generated components must produce a loader-compatible ELF");
            let mut bytes = Vec::new();
            composite.read_to_end(&mut bytes).unwrap();
            let header =
                object::elf::FileHeader64::<LittleEndian>::parse(bytes.as_slice()).unwrap();
            assert_eq!(header.e_type.get(LittleEndian), object::elf::ET_EXEC);
            assert_eq!(header.e_phnum.get(LittleEndian), 4);
            for program in header
                .program_headers(LittleEndian, bytes.as_slice())
                .unwrap()
            {
                assert_eq!(
                    program.p_paddr.get(LittleEndian) % loader_defs::kexec::COMPOSITE_ALIGNMENT,
                    0
                );
                assert_eq!(
                    program.p_align.get(LittleEndian),
                    loader_defs::kexec::COMPOSITE_ALIGNMENT
                );
            }
            if let Some(path) = std::env::var_os("OPENHCL_TEST_COMPOSITE_ELF") {
                std::fs::write(path, &bytes).expect("composite artifact must be writable");
            }
        }
    }

    struct Fixture {
        revision: IgvmRevision,
        platforms: Vec<IgvmPlatformHeader>,
        policy_size: u32,
        descriptor: KexecPayloadDescriptor,
        kernel: Vec<u8>,
        initrd: Vec<u8>,
        sidecar: Vec<u8>,
        sidecar_base: u64,
        sidecar_size: u64,
        bootstrap: Vec<u8>,
        bootstrap_base: u64,
        bootstrap_size: u64,
        command_line: Vec<u8>,
        command_line_base: u64,
        shim_params: Vec<u8>,
        shim_params_base: u64,
    }

    pub(super) fn kernel_fixture() -> Vec<u8> {
        let mut kernel = vec![0x37; PAGE_SIZE + 123];
        let header = object::elf::FileHeader64 {
            e_ident: object::elf::Ident {
                magic: *b"\x7fELF",
                class: object::elf::ELFCLASS64,
                data: object::elf::ELFDATA2LSB,
                version: object::elf::EV_CURRENT,
                os_abi: object::elf::ELFOSABI_NONE,
                abi_version: 0,
                padding: [0; 7],
            },
            e_type: object::U16::new(LittleEndian, object::elf::ET_EXEC),
            e_machine: object::U16::new(LittleEndian, object::elf::EM_X86_64),
            e_version: object::U32::new(LittleEndian, object::elf::EV_CURRENT.into()),
            e_entry: object::U64::new(LittleEndian, 0x100000),
            e_phoff: object::U64::new(LittleEndian, 64),
            e_shoff: object::U64::new(LittleEndian, 0),
            e_flags: object::U32::new(LittleEndian, 0),
            e_ehsize: object::U16::new(LittleEndian, 64),
            e_phentsize: object::U16::new(LittleEndian, 56),
            e_phnum: object::U16::new(LittleEndian, 1),
            e_shentsize: object::U16::new(LittleEndian, 0),
            e_shnum: object::U16::new(LittleEndian, 0),
            e_shstrndx: object::U16::new(LittleEndian, 0),
        };
        let program = object::elf::ProgramHeader64 {
            p_type: object::U32::new(LittleEndian, object::elf::PT_LOAD),
            p_flags: object::U32::new(LittleEndian, object::elf::PF_R | object::elf::PF_X),
            p_offset: object::U64::new(LittleEndian, 0),
            p_vaddr: object::U64::new(LittleEndian, 0x100000),
            p_paddr: object::U64::new(LittleEndian, 0x100000),
            p_filesz: object::U64::new(LittleEndian, kernel.len() as u64),
            p_memsz: object::U64::new(LittleEndian, kernel.len() as u64 + 4096),
            p_align: object::U64::new(LittleEndian, 4096),
        };
        kernel[..64].copy_from_slice(object::pod::bytes_of(&header));
        kernel[64..120].copy_from_slice(object::pod::bytes_of(&program));
        kernel
    }

    impl Fixture {
        fn new(policy_size: u32) -> Self {
            let kernel = kernel_fixture();
            let mut initrd = vec![0x5a; PAGE_SIZE + 17];
            initrd[PAGE_SIZE..].fill(0);
            let mut shim_params = ShimParamsRaw::new_zeroed();
            shim_params.initrd_size = initrd.len() as u64;
            shim_params.initrd_crc = crc32fast::hash(&initrd);
            let mut shim_params = shim_params.as_bytes().to_vec();
            shim_params.resize(PAGE_SIZE, 0);
            Self {
                revision: IgvmRevision::V1,
                platforms: vec![IgvmPlatformHeader::SupportedPlatform(
                    IGVM_VHS_SUPPORTED_PLATFORM {
                        compatibility_mask: 1,
                        highest_vtl: 2,
                        platform_type: IgvmPlatformType::VSM_ISOLATION,
                        platform_version: 1,
                        shared_gpa_boundary: 0,
                    },
                )],
                policy_size,
                descriptor: KexecPayloadDescriptor {
                    magic: KexecPayloadDescriptor::MAGIC,
                    version: KexecPayloadDescriptor::VERSION,
                    reserved: 0,
                    initrd_base: INITRD_GPA,
                    initrd_size: initrd.len() as u64,
                    custom_binary_base: KERNEL_GPA,
                    custom_binary_size: kernel.len() as u64,
                },
                kernel,
                initrd,
                sidecar: Vec::new(),
                sidecar_base: 0,
                sidecar_size: 0,
                bootstrap: Vec::new(),
                bootstrap_base: 0,
                bootstrap_size: 0,
                command_line: command_line_fixture(),
                command_line_base: COMMAND_LINE_GPA,
                shim_params,
                shim_params_base: SHIM_PARAMS_GPA,
            }
        }

        fn with_sidecar(mut self) -> Self {
            self.descriptor.version = KexecPayloadDescriptorV2::VERSION;
            self.sidecar = kernel_fixture();
            self.sidecar[16..18].copy_from_slice(&object::elf::ET_DYN.to_le_bytes());
            self.sidecar_base = SIDECAR_GPA;
            self.sidecar_size = self.sidecar.len() as u64;
            self
        }

        fn with_bootstrap(self) -> Self {
            let mut this = self.with_sidecar();
            this.descriptor.version = KexecPayloadDescriptorV4::VERSION;
            this.bootstrap = kernel_fixture();
            this.bootstrap_base = BOOTSTRAP_GPA;
            this.bootstrap_size = this.bootstrap.len() as u64;
            this
        }

        fn directives(&self) -> Vec<IgvmDirectiveHeader> {
            let config = ParavisorMeasuredVtl2Config {
                magic: ParavisorMeasuredVtl2Config::MAGIC,
                vtom_offset_bit: 0,
                padding: [0; 7],
                product_policy_size: self.policy_size,
                reserved: [0; 4],
            };
            let mut config_bytes = vec![0; CONFIG_SIZE as usize];
            config_bytes[..size_of::<ParavisorMeasuredVtl2Config>()]
                .copy_from_slice(config.as_bytes());
            let policy_end = size_of::<ParavisorMeasuredVtl2Config>() + self.policy_size as usize;
            config_bytes[size_of::<ParavisorMeasuredVtl2Config>()..policy_end].fill(0xa5);
            let offset = kexec_payload_descriptor_offset(self.policy_size).unwrap();
            config_bytes[offset..offset + size_of::<KexecPayloadDescriptor>()]
                .copy_from_slice(self.descriptor.as_bytes());
            if matches!(
                self.descriptor.version,
                KexecPayloadDescriptorV2::VERSION
                    | KexecPayloadDescriptorV3::VERSION
                    | KexecPayloadDescriptorV4::VERSION
            ) {
                let descriptor = KexecPayloadDescriptorV2 {
                    common: self.descriptor,
                    sidecar_base: self.sidecar_base,
                    sidecar_size: self.sidecar_size,
                };
                config_bytes[offset..offset + size_of::<KexecPayloadDescriptorV2>()]
                    .copy_from_slice(descriptor.as_bytes());
                if self.descriptor.version != KexecPayloadDescriptorV2::VERSION {
                    let descriptor = KexecPayloadDescriptorV3 {
                        common: descriptor,
                        bootstrap_base: self.bootstrap_base,
                        bootstrap_size: self.bootstrap_size,
                    };
                    config_bytes[offset..offset + size_of::<KexecPayloadDescriptorV3>()]
                        .copy_from_slice(descriptor.as_bytes());
                    if self.descriptor.version == KexecPayloadDescriptorV4::VERSION {
                        let descriptor = KexecPayloadDescriptorV4 {
                            common: descriptor,
                            command_line_base: self.command_line_base,
                            shim_params_base: self.shim_params_base,
                        };
                        config_bytes[offset..offset + size_of::<KexecPayloadDescriptorV4>()]
                            .copy_from_slice(descriptor.as_bytes());
                    }
                }
            }
            let mut directives = Vec::new();
            for (base, bytes) in [
                (CONFIG_GPA, config_bytes.as_slice()),
                (KERNEL_GPA, self.kernel.as_slice()),
                (INITRD_GPA, self.initrd.as_slice()),
                (SIDECAR_GPA, self.sidecar.as_slice()),
                (BOOTSTRAP_GPA, self.bootstrap.as_slice()),
                (COMMAND_LINE_GPA, self.command_line.as_slice()),
                (SHIM_PARAMS_GPA, self.shim_params.as_slice()),
            ] {
                for (index, chunk) in bytes.chunks(PAGE_SIZE).enumerate() {
                    directives.push(IgvmDirectiveHeader::PageData {
                        gpa: base + (index * PAGE_SIZE) as u64,
                        compatibility_mask: 1,
                        flags: IgvmPageDataFlags::new(),
                        data_type: IgvmPageDataType::NORMAL,
                        data: if chunk.iter().all(|byte| *byte == 0) {
                            Vec::new()
                        } else {
                            chunk.to_vec()
                        },
                    });
                }
            }
            directives
        }

        fn serialize(&self, directives: Vec<IgvmDirectiveHeader>) -> Vec<u8> {
            let file = IgvmFile::new(
                self.revision,
                self.platforms.clone(),
                Vec::new(),
                directives,
            )
            .unwrap();
            let mut data = Vec::new();
            file.serialize(&mut data).unwrap();
            data
        }

        fn image(&self) -> Vec<u8> {
            self.serialize(self.directives())
        }
    }

    fn page_mut(directives: &mut [IgvmDirectiveHeader], address: u64) -> &mut IgvmDirectiveHeader {
        directives
            .iter_mut()
            .find(|directive| matches!(directive, IgvmDirectiveHeader::PageData { gpa, .. } if *gpa == address))
            .unwrap()
    }

    fn mutate_header<T: FromBytes + IntoBytes + Immutable + KnownLayout>(
        data: &mut [u8],
        offset: usize,
        change: impl FnOnce(&mut T),
    ) {
        let bytes = &mut data[offset..offset + size_of::<T>()];
        let mut header = T::read_from_bytes(bytes).unwrap();
        change(&mut header);
        bytes.copy_from_slice(header.as_bytes());
    }

    fn variable_offset(data: &[u8], typ: IgvmVariableHeaderType) -> usize {
        let (fixed, _) = IGVM_FIXED_HEADER::read_from_prefix(data).unwrap();
        let mut offset = fixed.variable_header_offset as usize;
        let end = offset + fixed.variable_header_size as usize;
        while offset < end {
            let (header, _) = IGVM_VHS_VARIABLE_HEADER::read_from_prefix(&data[offset..]).unwrap();
            if header.typ == typ {
                return offset;
            }
            offset += size_of::<IGVM_VHS_VARIABLE_HEADER>() + ((header.length as usize + 7) & !7);
        }
        panic!("missing fixture header {typ:?}")
    }

    #[test]
    fn extracts_exact_payload_and_implicit_zero_page() {
        let fixture = Fixture::new(9);
        let mut directives = fixture.directives();
        let IgvmDirectiveHeader::PageData { data: config, .. } =
            page_mut(&mut directives, CONFIG_GPA).clone()
        else {
            unreachable!()
        };
        directives.reverse();
        let payload = extract_payload(&fixture.serialize(directives)).unwrap();
        assert_eq!(payload.kernel, fixture.kernel);
        assert_eq!(payload.initrd, fixture.initrd);
        assert_eq!(payload.kernel.len(), PAGE_SIZE + 123);
        assert_eq!(payload.initrd.len(), PAGE_SIZE + 17);
        assert!(payload.sidecar.is_none());
        assert_eq!(payload.measured_config, config);
    }

    #[test]
    fn extracts_v2_sidecar_exact_bytes() {
        for policy_size in [0, 9, 4008] {
            let fixture = Fixture::new(policy_size).with_sidecar();
            let payload = extract_payload(&fixture.image()).unwrap();
            assert_eq!(payload.kernel, fixture.kernel);
            assert_eq!(payload.initrd, fixture.initrd);
            assert_eq!(payload.sidecar.as_deref(), Some(fixture.sidecar.as_slice()));
        }
    }

    #[test]
    fn extracts_v2_without_sidecar() {
        let mut fixture = Fixture::new(0);
        fixture.descriptor.version = KexecPayloadDescriptorV2::VERSION;
        assert!(extract_payload(&fixture.image()).unwrap().sidecar.is_none());
    }

    #[test]
    fn extracts_v3_bootstrap_but_requires_v4_to_stage() {
        let mut fixture = Fixture::new(0).with_bootstrap();
        fixture.descriptor.version = KexecPayloadDescriptorV3::VERSION;
        let payload = extract_payload(&fixture.image()).unwrap();
        assert_eq!(
            payload.bootstrap.as_deref(),
            Some(fixture.bootstrap.as_slice())
        );
        assert!(payload.command_line.is_none());
        assert!(stage_kernel(&payload, None, &record_fixture()).is_err());
        assert!(
            prepare_kexec(fixture.image(), false, &boot_dt_fixture())
                .unwrap_err()
                .to_string()
                .contains("requires descriptor V4")
        );
        fixture.bootstrap_base = fixture.sidecar_base;
        assert!(matches!(
            extract_payload(&fixture.image()),
            Err(ExtractError::OverlappingPayloads)
        ));
        fixture.bootstrap_base = 0;
        assert!(matches!(
            extract_payload(&fixture.image()),
            Err(ExtractError::InvalidDescriptor)
        ));
    }

    #[test]
    fn extracts_v4_boot_pages_and_checks_staging_requirements() {
        let fixture = Fixture::new(0).with_bootstrap();
        let payload = extract_payload(&fixture.image()).unwrap();
        assert_eq!(
            payload.command_line.as_deref(),
            Some(fixture.command_line.as_slice())
        );
        assert_eq!(payload.initrd, fixture.initrd);
        assert!(
            prepare_kexec(fixture.image(), true, &boot_dt_fixture())
                .unwrap_err()
                .to_string()
                .contains("active sidecar")
        );
    }

    #[test]
    fn v4_boot_pages_are_validated() {
        for variant in 0..6 {
            let mut fixture = Fixture::new(0).with_bootstrap();
            let expected = match variant {
                0 => {
                    fixture.initrd[0] ^= 1;
                    ExtractError::InitrdCrc
                }
                1 => {
                    let crc = core::mem::offset_of!(ShimParamsRaw, initrd_crc);
                    fixture.shim_params[crc] ^= 1;
                    ExtractError::InitrdCrc
                }
                2 => {
                    fixture.command_line[..2].copy_from_slice(&7u16.to_le_bytes());
                    ExtractError::InvalidCommandLine
                }
                3 => {
                    fixture.command_line[2..4].copy_from_slice(&4093u16.to_le_bytes());
                    ExtractError::InvalidCommandLine
                }
                4 => {
                    fixture.command_line[4] = 0xff;
                    ExtractError::InvalidCommandLine
                }
                _ => {
                    fixture.command_line_base = KERNEL_GPA;
                    ExtractError::OverlappingPayloads
                }
            };
            let error = extract_payload(&fixture.image()).unwrap_err();
            assert_eq!(
                std::mem::discriminant(&error),
                std::mem::discriminant(&expected),
                "variant {variant}: {error}"
            );
        }
    }

    #[test]
    fn sidecar_handoff_is_rejected_before_staging() {
        let fixture = Fixture::new(0).with_sidecar();
        let error = prepare_kexec(fixture.image(), false, &boot_dt_fixture()).unwrap_err();
        assert!(error.to_string().contains("requires descriptor V4"));
    }

    #[test]
    fn boot_record_describes_running_layout() {
        let regions = [0x1000_0000..0x1020_0000, 0x1020_0000..0x1040_0000];
        let record = boot_record(&boot_dt_fixture(), Some(&regions)).unwrap();
        assert_eq!(record.as_bytes(), record_fixture().as_bytes());

        let record = boot_record(&boot_dt_fixture(), None).unwrap();
        assert_eq!(record.kexec_sidecar_regions[1].size, 0);

        let mut released = boot_dt_fixture();
        let config = released.config_ranges[0];
        let dt = config.start() + PARAVISOR_CONFIG_DEVICE_TREE_PAGE_INDEX * hvdef::HV_PAGE_SIZE;
        released.config_ranges = vec![
            MemoryRange::new(config.start()..dt),
            MemoryRange::new(
                dt + PARAVISOR_CONFIG_DEVICE_TREE_SIZE_PAGES * hvdef::HV_PAGE_SIZE..config.end(),
            ),
        ];
        assert!(
            boot_record(&released, None)
                .unwrap_err()
                .to_string()
                .contains("released the host device tree")
        );

        let mut isolated = boot_dt_fixture();
        isolated.isolation = bootloader_fdt_parser::IsolationType::Vbs;
        assert!(boot_record(&isolated, None).is_err());

        let mut overlapping = boot_dt_fixture();
        overlapping.vtl2_reserved_range = MemoryRange::new(0xa00_0000..0xa00_4000);
        assert!(boot_record(&overlapping, None).is_err());
    }

    #[test]
    fn invalid_sidecar_ranges_are_rejected() {
        for variant in 0..9 {
            let mut fixture = Fixture::new(0).with_sidecar();
            match variant {
                0 => fixture.sidecar_base = 0,
                1 => fixture.sidecar_size = 0,
                2 => fixture.sidecar_base = CONFIG_GPA,
                3 => fixture.sidecar_base = KERNEL_GPA,
                4 => fixture.sidecar_base = INITRD_GPA,
                5 => fixture.sidecar_base += 1,
                6 => fixture.sidecar_base = u64::MAX - PAGE_SIZE as u64 + 1,
                7 => fixture.sidecar_size = MAX_SERVICING_IGVM_SIZE as u64 + 1,
                _ => {
                    fixture.sidecar_base = 0x40000000;
                    fixture.sidecar_size = MAX_SERVICING_IGVM_SIZE as u64;
                }
            }
            assert!(
                matches!(
                    extract_payload(&fixture.image()),
                    Err(ExtractError::InvalidDescriptor
                        | ExtractError::OverlappingPayloads
                        | ExtractError::InvalidRange
                        | ExtractError::TooLarge)
                ),
                "variant {variant}"
            );
        }
    }

    #[test]
    fn sidecar_pages_must_be_present_private_and_measured() {
        let fixture = Fixture::new(0).with_sidecar();
        for flags in [
            IgvmPageDataFlags::new().with_unmeasured(true),
            IgvmPageDataFlags::new().with_shared(true),
        ] {
            let mut directives = fixture.directives();
            if let IgvmDirectiveHeader::PageData {
                flags: page_flags, ..
            } = page_mut(&mut directives, SIDECAR_GPA)
            {
                *page_flags = flags;
            }
            assert!(matches!(
                extract_payload(&fixture.serialize(directives)),
                Err(ExtractError::InvalidPage(SIDECAR_GPA))
            ));
        }
        let mut directives = fixture.directives();
        directives.retain(|directive| {
            !matches!(directive,
            IgvmDirectiveHeader::PageData { gpa, .. } if *gpa == SIDECAR_GPA + PAGE_SIZE as u64)
        });
        assert!(matches!(
            extract_payload(&fixture.serialize(directives)),
            Err(ExtractError::MissingPage(_))
        ));
    }

    #[test]
    fn sidecar_requires_valid_elf_and_executable_entry() {
        for variant in 0..10 {
            let mut fixture = Fixture::new(0).with_sidecar();
            match variant {
                0 => fixture.sidecar[0] = 0,
                1 => fixture.sidecar[5] = object::elf::ELFDATA2MSB,
                2 => fixture.sidecar[16..18].copy_from_slice(&object::elf::ET_REL.to_le_bytes()),
                3 => {
                    fixture.sidecar[18..20].copy_from_slice(&object::elf::EM_AARCH64.to_le_bytes())
                }
                4 => fixture.sidecar[24..32].copy_from_slice(&0u64.to_le_bytes()),
                5 => fixture.sidecar[68..72].copy_from_slice(&object::elf::PF_R.to_le_bytes()),
                6 => fixture.sidecar[72..80].copy_from_slice(&u64::MAX.to_le_bytes()),
                7 => fixture.sidecar[104..112].copy_from_slice(&1u64.to_le_bytes()),
                8 => fixture.sidecar[112..120].copy_from_slice(&3u64.to_le_bytes()),
                _ => fixture.sidecar[24..32]
                    .copy_from_slice(&(0x100000 + fixture.sidecar_size).to_le_bytes()),
            }
            assert!(
                extract_payload(&fixture.image()).is_err(),
                "variant {variant}"
            );
        }
    }

    #[test]
    fn v2_descriptor_must_fit_entirely_in_config() {
        let fixture = Fixture::new(4024);
        let mut directives = fixture.directives();
        if let IgvmDirectiveHeader::PageData { data, .. } = page_mut(&mut directives, CONFIG_GPA) {
            let offset = kexec_payload_descriptor_offset(fixture.policy_size).unwrap();
            mutate_header::<KexecPayloadDescriptor>(data, offset, |descriptor| {
                descriptor.version = KexecPayloadDescriptorV2::VERSION;
            });
        }
        assert!(matches!(
            extract_payload(&fixture.serialize(directives)),
            Err(ExtractError::InvalidDescriptor)
        ));
    }

    #[test]
    fn extracts_v2_x64() {
        let mut fixture = Fixture::new(0);
        fixture.revision = IgvmRevision::V2 {
            arch: Arch::X64,
            page_size: PAGE_SIZE as u32,
        };
        let payload = extract_payload(&fixture.image()).unwrap();
        assert_eq!(payload.kernel, fixture.kernel);
        assert_eq!(payload.initrd, fixture.initrd);
    }

    #[test]
    fn descriptor_after_large_policy_uses_complete_config_region() {
        let policy_size = CONFIG_SIZE as usize
            - size_of::<ParavisorMeasuredVtl2Config>()
            - size_of::<KexecPayloadDescriptor>();
        let fixture = Fixture::new(policy_size as u32);
        let payload = extract_payload(&fixture.image()).unwrap();
        assert_eq!(payload.kernel, fixture.kernel);
        assert_eq!(payload.initrd, fixture.initrd);
    }

    #[test]
    fn multipage_policy_obeys_descriptor_region_budget() {
        let policy_size = PAGE_SIZE as u32 + 9;
        if kexec_payload_descriptor_offset(policy_size).is_some() {
            let fixture = Fixture::new(policy_size);
            let payload = extract_payload(&fixture.image()).unwrap();
            assert_eq!(payload.kernel, fixture.kernel);
            assert_eq!(payload.initrd, fixture.initrd);
        } else {
            let fixture = Fixture::new(9);
            let mut directives = fixture.directives();
            if let IgvmDirectiveHeader::PageData { data, .. } =
                page_mut(&mut directives, CONFIG_GPA)
            {
                mutate_header::<ParavisorMeasuredVtl2Config>(data, 0, |config| {
                    config.product_policy_size = policy_size;
                });
            }
            assert!(matches!(
                extract_payload(&fixture.serialize(directives)),
                Err(ExtractError::InvalidConfig)
            ));
        }
    }

    #[test]
    fn missing_payload_or_config_page_is_rejected() {
        let fixture = Fixture::new(9);
        for address in [
            CONFIG_GPA,
            KERNEL_GPA,
            KERNEL_GPA + PAGE_SIZE as u64,
            INITRD_GPA + PAGE_SIZE as u64,
        ] {
            let mut directives = fixture.directives();
            directives.retain(|directive| !matches!(directive, IgvmDirectiveHeader::PageData { gpa, .. } if *gpa == address));
            assert!(extract_payload(&fixture.serialize(directives)).is_err());
        }
    }

    #[test]
    fn duplicate_gpa_is_rejected() {
        let fixture = Fixture::new(9);
        let mut directives = fixture.directives();
        directives.push(page_mut(&mut fixture.directives(), KERNEL_GPA).clone());
        assert!(matches!(
            extract_payload(&fixture.serialize(directives)),
            Err(ExtractError::DuplicatePage(KERNEL_GPA))
        ));
    }

    #[test]
    fn incompatible_pages_do_not_supply_or_duplicate_payload() {
        let fixture = Fixture::new(9);
        let mut directives = fixture.directives();
        let mut extra = page_mut(&mut fixture.directives(), CONFIG_GPA).clone();
        if let IgvmDirectiveHeader::PageData {
            compatibility_mask, ..
        } = &mut extra
        {
            *compatibility_mask = 2;
        }
        directives.push(extra);
        assert!(extract_payload(&fixture.serialize(directives)).is_ok());
        let mut directives = fixture.directives();
        if let IgvmDirectiveHeader::PageData {
            compatibility_mask, ..
        } = page_mut(&mut directives, KERNEL_GPA)
        {
            *compatibility_mask = 2;
        }
        assert!(matches!(
            extract_payload(&fixture.serialize(directives)),
            Err(ExtractError::MissingPage(KERNEL_GPA))
        ));
    }

    #[test]
    fn unmeasured_shared_and_special_pages_are_rejected() {
        let fixture = Fixture::new(9);
        for address in [
            CONFIG_GPA,
            KERNEL_GPA,
            INITRD_GPA,
            INITRD_GPA + PAGE_SIZE as u64,
        ] {
            for flags in [
                IgvmPageDataFlags::new().with_unmeasured(true),
                IgvmPageDataFlags::new().with_shared(true),
            ] {
                let mut directives = fixture.directives();
                if let IgvmDirectiveHeader::PageData {
                    flags: page_flags, ..
                } = page_mut(&mut directives, address)
                {
                    *page_flags = flags;
                }
                assert!(matches!(
                    extract_payload(&fixture.serialize(directives)),
                    Err(ExtractError::InvalidPage(_))
                ));
            }
        }
        let mut directives = fixture.directives();
        if let IgvmDirectiveHeader::PageData { data_type, .. } =
            page_mut(&mut directives, INITRD_GPA)
        {
            *data_type = IgvmPageDataType::SECRETS;
        }
        assert!(matches!(
            extract_payload(&fixture.serialize(directives)),
            Err(ExtractError::InvalidPage(INITRD_GPA))
        ));
    }

    #[test]
    fn ambiguous_config_is_rejected() {
        let fixture = Fixture::new(9);
        let mut directives = fixture.directives();
        let mut extra = page_mut(&mut fixture.directives(), CONFIG_GPA).clone();
        if let IgvmDirectiveHeader::PageData { gpa, .. } = &mut extra {
            *gpa = 0x40000;
        }
        directives.push(extra);
        assert!(matches!(
            extract_payload(&fixture.serialize(directives)),
            Err(ExtractError::ConfigCount)
        ));
    }

    #[test]
    fn missing_or_unsupported_descriptor_is_rejected() {
        for variant in 0..3 {
            let mut fixture = Fixture::new(9);
            match variant {
                0 => fixture.descriptor.magic = 0,
                1 => fixture.descriptor.version = KexecPayloadDescriptorV3::VERSION + 1,
                _ => fixture.descriptor.reserved = 1,
            }
            assert!(matches!(
                extract_payload(&fixture.image()),
                Err(ExtractError::InvalidDescriptor)
            ));
        }
    }

    #[test]
    fn invalid_config_fields_and_policy_length_are_rejected() {
        for variant in 0..4 {
            let fixture = Fixture::new(9);
            let mut directives = fixture.directives();
            if let IgvmDirectiveHeader::PageData { data, .. } =
                page_mut(&mut directives, CONFIG_GPA)
            {
                mutate_header::<ParavisorMeasuredVtl2Config>(data, 0, |config| match variant {
                    0 => config.vtom_offset_bit = 47,
                    1 => config.padding[0] = 1,
                    2 => config.reserved[0] = 1,
                    _ => config.product_policy_size = u32::MAX,
                });
            }
            assert!(matches!(
                extract_payload(&fixture.serialize(directives)),
                Err(ExtractError::InvalidConfig)
            ));
        }
    }

    #[test]
    fn overlapping_ranges_are_rejected() {
        for variant in 0..3 {
            let mut fixture = Fixture::new(9);
            match variant {
                0 => fixture.descriptor.initrd_base = KERNEL_GPA + PAGE_SIZE as u64,
                1 => fixture.descriptor.initrd_base = CONFIG_GPA,
                _ => fixture.descriptor.custom_binary_base = CONFIG_GPA,
            }
            assert!(matches!(
                extract_payload(&fixture.image()),
                Err(ExtractError::OverlappingPayloads)
            ));
        }
    }

    #[test]
    fn invalid_overflowing_and_oversized_payload_ranges_are_rejected() {
        for variant in 0..6 {
            let mut fixture = Fixture::new(9);
            match variant {
                0 => fixture.descriptor.initrd_size = 0,
                1 => fixture.descriptor.custom_binary_size = u64::MAX,
                2 => fixture.descriptor.initrd_base = u64::MAX - 4095,
                3 => fixture.descriptor.custom_binary_base += 1,
                4 => fixture.descriptor.initrd_size = MAX_SERVICING_IGVM_SIZE as u64 + 1,
                _ => {
                    fixture.descriptor.initrd_base = 0x40000000;
                    fixture.descriptor.initrd_size = MAX_SERVICING_IGVM_SIZE as u64;
                }
            }
            assert!(matches!(
                extract_payload(&fixture.image()),
                Err(ExtractError::InvalidRange | ExtractError::TooLarge)
            ));
        }
    }

    #[test]
    fn malformed_or_wrong_elf_is_rejected() {
        for variant in 0..9 {
            let mut fixture = Fixture::new(9);
            match variant {
                0 => fixture.kernel[0] = 0,
                1 => fixture.kernel[5] = object::elf::ELFDATA2MSB,
                2 => fixture.kernel[16..18].copy_from_slice(&object::elf::ET_DYN.to_le_bytes()),
                3 => fixture.kernel[18..20].copy_from_slice(&object::elf::EM_AARCH64.to_le_bytes()),
                4 => fixture.kernel[56..58].copy_from_slice(&0u16.to_le_bytes()),
                5 => fixture.kernel[72..80].copy_from_slice(&u64::MAX.to_le_bytes()),
                6 => fixture.kernel[104..112].copy_from_slice(&1u64.to_le_bytes()),
                7 => fixture.kernel[32..40].copy_from_slice(&u64::MAX.to_le_bytes()),
                _ => fixture.kernel[64..68].copy_from_slice(&object::elf::PT_NOTE.to_le_bytes()),
            }
            assert!(extract_payload(&fixture.image()).is_err());
        }
    }

    #[test]
    fn unsupported_platforms_and_architecture_are_rejected() {
        for variant in 0..5 {
            let mut fixture = Fixture::new(9);
            let IgvmPlatformHeader::SupportedPlatform(platform) = &mut fixture.platforms[0];
            match variant {
                0 => platform.highest_vtl = 0,
                1 => {}
                2 => {
                    platform.platform_type = IgvmPlatformType::NATIVE;
                    platform.highest_vtl = 0;
                }
                3 => {
                    fixture.revision = IgvmRevision::V2 {
                        arch: Arch::AArch64,
                        page_size: PAGE_SIZE as u32,
                    }
                }
                _ => fixture
                    .platforms
                    .push(IgvmPlatformHeader::SupportedPlatform(
                        IGVM_VHS_SUPPORTED_PLATFORM {
                            compatibility_mask: 2,
                            highest_vtl: 0,
                            platform_type: IgvmPlatformType::NATIVE,
                            platform_version: 1,
                            shared_gpa_boundary: 0,
                        },
                    )),
            }
            let mut data = fixture.image();
            if variant == 1 {
                let offset =
                    variable_offset(&data, IgvmVariableHeaderType::IGVM_VHT_SUPPORTED_PLATFORM) + 8;
                mutate_header::<IGVM_VHS_SUPPORTED_PLATFORM>(&mut data, offset, |platform| {
                    platform.shared_gpa_boundary = 1 << 47;
                });
            }
            assert!(matches!(
                extract_payload(&data),
                Err(ExtractError::UnsupportedPlatform)
            ));
        }
    }

    #[test]
    fn malformed_fixed_and_variable_headers_are_rejected_before_parser() {
        let fixture = Fixture::new(9);
        for variant in 0..7 {
            let mut data = fixture.image();
            mutate_header::<IGVM_FIXED_HEADER>(&mut data, 0, |header| match variant {
                0 => header.magic = 0,
                1 => header.total_file_size += 1,
                2 => header.variable_header_offset = u32::MAX - 7,
                3 => header.variable_header_size = u32::MAX,
                4 => header.variable_header_offset = 8,
                5 => header.variable_header_offset += 1,
                _ => header.variable_header_size -= 1,
            });
            assert!(matches!(
                preflight_igvm(&data),
                Err(ExtractError::MalformedIgvm(_))
            ));
        }
        for length in [0, 1, u32::MAX] {
            let mut data = fixture.image();
            let offset = variable_offset(&data, IgvmVariableHeaderType::IGVM_VHT_PAGE_DATA);
            mutate_header::<IGVM_VHS_VARIABLE_HEADER>(&mut data, offset, |header| {
                header.length = length
            });
            assert!(matches!(
                preflight_igvm(&data),
                Err(ExtractError::MalformedIgvm(_))
            ));
        }
        assert!(preflight_igvm(&[]).is_err());
        assert!(preflight_igvm(&fixture.image()[..20]).is_err());
    }

    #[test]
    fn invalid_v2_page_size_is_rejected_before_parser() {
        let mut fixture = Fixture::new(9);
        fixture.revision = IgvmRevision::V2 {
            arch: Arch::X64,
            page_size: PAGE_SIZE as u32,
        };
        let mut data = fixture.image();
        mutate_header::<IGVM_FIXED_HEADER_V2>(&mut data, 0, |header| header.page_size = 0x200000);
        assert!(matches!(
            preflight_igvm(&data),
            Err(ExtractError::UnsupportedPlatform)
        ));
    }

    #[test]
    fn invalid_page_offsets_are_rejected_even_when_filtered() {
        let fixture = Fixture::new(9);
        for variant in 0..3 {
            let mut data = fixture.image();
            let (fixed, _) = IGVM_FIXED_HEADER::read_from_prefix(&data).unwrap();
            let offset = variable_offset(&data, IgvmVariableHeaderType::IGVM_VHT_PAGE_DATA) + 8;
            let invalid_offset = match variant {
                0 => fixed.variable_header_offset + fixed.variable_header_size - 1,
                1 => data.len() as u32 - PAGE_SIZE as u32 + 1,
                _ => u32::MAX,
            };
            mutate_header::<IGVM_VHS_PAGE_DATA>(&mut data, offset, |page| {
                page.file_offset = invalid_offset;
                page.compatibility_mask = 2;
            });
            assert!(matches!(
                extract_payload(&data),
                Err(ExtractError::MalformedIgvm(_))
            ));
        }
    }

    #[test]
    fn parameter_area_offsets_and_expansion_are_bounded() {
        let fixture = Fixture::new(9);
        let mut directives = fixture.directives();
        directives.push(IgvmDirectiveHeader::ParameterArea {
            number_of_bytes: PAGE_SIZE as u64,
            parameter_area_index: 0,
            initial_data: vec![1; PAGE_SIZE],
        });
        for variant in 0..3 {
            let mut data = fixture.serialize(directives.clone());
            let offset =
                variable_offset(&data, IgvmVariableHeaderType::IGVM_VHT_PARAMETER_AREA) + 8;
            mutate_header::<IGVM_VHS_PARAMETER_AREA>(&mut data, offset, |area| match variant {
                0 => area.file_offset = 1,
                1 => area.number_of_bytes = u64::MAX,
                _ => {
                    area.file_offset = 0;
                    area.number_of_bytes = MAX_SERVICING_IGVM_SIZE as u64;
                }
            });
            assert!(preflight_igvm(&data).is_err());
        }
    }

    fn context_fixture() -> Vec<u8> {
        let fixture = Fixture::new(9);
        let mut directives = fixture.directives();
        directives.push(IgvmDirectiveHeader::X64VbsVpContext {
            vtl: igvm::hv_defs::Vtl::Vtl2,
            registers: vec![
                igvm::registers::X86Register::Rip(0x100000),
                igvm::registers::X86Register::Rip(0),
            ],
            compatibility_mask: 1,
        });
        fixture.serialize(directives)
    }

    fn raw_preflight_fixture(headers: &[(IgvmVariableHeaderType, &[u8])], data: &[u8]) -> Vec<u8> {
        let platform = IGVM_VHS_SUPPORTED_PLATFORM {
            compatibility_mask: 1,
            highest_vtl: 2,
            platform_type: IgvmPlatformType::VSM_ISOLATION,
            platform_version: 1,
            shared_gpa_boundary: 0,
        };
        let mut variable_headers = Vec::new();
        for (typ, body) in std::iter::once((
            IgvmVariableHeaderType::IGVM_VHT_SUPPORTED_PLATFORM,
            platform.as_bytes(),
        ))
        .chain(headers.iter().copied())
        {
            variable_headers.extend_from_slice(
                IGVM_VHS_VARIABLE_HEADER {
                    typ,
                    length: body.len() as u32,
                }
                .as_bytes(),
            );
            variable_headers.extend_from_slice(body);
            variable_headers.resize((variable_headers.len() + 7) & !7, 0);
        }
        let fixed = IGVM_FIXED_HEADER {
            magic: igvm_defs::IGVM_MAGIC_VALUE,
            format_version: igvm_defs::IGVM_FORMAT_VERSION_1,
            variable_header_offset: size_of::<IGVM_FIXED_HEADER>() as u32,
            variable_header_size: variable_headers.len() as u32,
            total_file_size: (size_of::<IGVM_FIXED_HEADER>() + variable_headers.len() + data.len())
                as u32,
            checksum: 0,
        };
        let mut image = fixed.as_bytes().to_vec();
        image.extend_from_slice(&variable_headers);
        image.extend_from_slice(data);
        image
    }

    #[test]
    fn relocation_arithmetic_is_preflighted() {
        for variant in 0..3 {
            let mut region = IGVM_VHS_RELOCATABLE_REGION::new_zeroed();
            region.compatibility_mask = 1;
            region.relocation_alignment = igvm_defs::PAGE_SIZE_4K;
            region.relocation_region_size = igvm_defs::PAGE_SIZE_4K;
            match variant {
                0 => region.relocation_alignment = 0,
                1 => region.relocation_region_size = 0,
                _ => region.relocation_region_gpa = u64::MAX - 4095,
            }
            let data = raw_preflight_fixture(
                &[(
                    IgvmVariableHeaderType::IGVM_VHT_RELOCATABLE_REGION,
                    region.as_bytes(),
                )],
                &[0],
            );
            assert!(preflight_igvm(&data).is_err());
        }
        for size in [0, igvm_defs::PAGE_SIZE_4K] {
            let mut region = IGVM_VHS_PAGE_TABLE_RELOCATION::new_zeroed();
            region.compatibility_mask = 1;
            region.gpa = u64::MAX - 4095;
            region.size = size;
            let data = raw_preflight_fixture(
                &[(
                    IgvmVariableHeaderType::IGVM_VHT_PAGE_TABLE_RELOCATION_REGION,
                    region.as_bytes(),
                )],
                &[0],
            );
            assert!(matches!(
                preflight_igvm(&data),
                Err(ExtractError::InvalidRange)
            ));
        }
    }

    #[test]
    fn repeated_context_expansion_is_bounded() {
        let register_count = 4096;
        let context_count =
            MAX_SERVICING_IGVM_SIZE / (register_count * size_of::<VbsVpContextRegister>()) + 1;
        let mut context = IGVM_VHS_VP_CONTEXT::new_zeroed();
        context.compatibility_mask = 1;
        let context_header_size =
            size_of::<IGVM_VHS_VARIABLE_HEADER>() + ((size_of::<IGVM_VHS_VP_CONTEXT>() + 7) & !7);
        context.file_offset = (size_of::<IGVM_FIXED_HEADER>()
            + size_of::<IGVM_VHS_VARIABLE_HEADER>()
            + size_of::<IGVM_VHS_SUPPORTED_PLATFORM>()
            + context_count * context_header_size) as u32;
        let headers = vec![
            (
                IgvmVariableHeaderType::IGVM_VHT_VP_CONTEXT,
                context.as_bytes()
            );
            context_count
        ];
        let mut registers = VbsVpContextHeader {
            register_count: register_count as u32,
        }
        .as_bytes()
        .to_vec();
        registers.resize(
            registers.len() + register_count * size_of::<VbsVpContextRegister>(),
            0,
        );
        let data = raw_preflight_fixture(&headers, &registers);
        assert!(data.len() < MAX_SERVICING_IGVM_SIZE);
        assert!(matches!(preflight_igvm(&data), Err(ExtractError::TooLarge)));
    }

    #[test]
    fn vbs_context_assertions_offsets_and_expansion_are_preflighted() {
        let original = context_fixture();
        assert!(extract_payload(&original).is_ok());
        for variant in 0..5 {
            let mut data = original.clone();
            let offset = variable_offset(&data, IgvmVariableHeaderType::IGVM_VHT_VP_CONTEXT) + 8;
            let (context, _) = IGVM_VHS_VP_CONTEXT::read_from_prefix(&data[offset..]).unwrap();
            let context_start = context.file_offset as usize;
            match variant {
                0 | 1 => {
                    let invalid_offset = if variant == 0 { 1 } else { data.len() as u32 };
                    mutate_header::<IGVM_VHS_VP_CONTEXT>(&mut data, offset, |context| {
                        context.file_offset = invalid_offset;
                        context.compatibility_mask = 2;
                    });
                }
                2 => mutate_header::<IGVM_VHS_VP_CONTEXT>(&mut data, offset, |context| {
                    context.vp_index = 1
                }),
                3 => mutate_header::<VbsVpContextHeader>(&mut data, context_start, |context| {
                    context.register_count = u32::MAX
                }),
                _ => {
                    let register_offset = context_start
                        + size_of::<VbsVpContextHeader>()
                        + size_of::<VbsVpContextRegister>();
                    mutate_header::<VbsVpContextRegister>(&mut data, register_offset, |register| {
                        register.vtl = 0
                    });
                }
            }
            assert!(preflight_igvm(&data).is_err());
        }
    }

    #[test]
    fn repeated_page_expansion_is_bounded_including_zero_pages() {
        let fixture = Fixture::new(9);
        let count = MAX_SERVICING_IGVM_SIZE / PAGE_SIZE + 1;
        for zero in [false, true] {
            let page = IgvmDirectiveHeader::PageData {
                gpa: 0,
                compatibility_mask: 2,
                flags: IgvmPageDataFlags::new(),
                data_type: IgvmPageDataType::NORMAL,
                data: if zero { Vec::new() } else { vec![1; PAGE_SIZE] },
            };
            let mut directives = fixture.directives();
            directives.extend(std::iter::repeat_n(page, count));
            let data = fixture.serialize(directives);
            assert!(data.len() < MAX_SERVICING_IGVM_SIZE);
            assert!(matches!(preflight_igvm(&data), Err(ExtractError::TooLarge)));
        }
    }

    #[test]
    fn oversized_input_is_rejected() {
        let data = vec![0; MAX_SERVICING_IGVM_SIZE + 1];
        assert!(matches!(
            extract_payload(&data),
            Err(ExtractError::TooLarge)
        ));
    }

    #[test]
    fn staged_file_is_memfd_with_exact_payload() {
        let mut file = stage_file(b"servicing payload", "openhcl-kexec-test").unwrap();
        let metadata = file.metadata().unwrap();
        assert_eq!(metadata.nlink(), 0);
        assert_eq!(metadata.len(), b"servicing payload".len() as u64);
        assert!(metadata.is_file());
        let target = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).unwrap();
        assert_eq!(
            target.to_str().unwrap(),
            "/memfd:openhcl-kexec-test (deleted)"
        );
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"servicing payload");
    }

    #[test]
    fn staged_memfds_with_the_same_name_are_independent() {
        let mut kernel = stage_file(b"kernel bytes", "openhcl-kexec-test").unwrap();
        let mut initrd = stage_file(b"initrd bytes", "openhcl-kexec-test").unwrap();
        assert_ne!(
            kernel.metadata().unwrap().ino(),
            initrd.metadata().unwrap().ino()
        );
        let mut bytes = Vec::new();
        kernel.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"kernel bytes");
        bytes.clear();
        initrd.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"initrd bytes");
    }

    #[test]
    fn staged_memfd_rejects_invalid_name() {
        assert!(stage_file(b"payload", "invalid\0name").is_err());
    }
}
