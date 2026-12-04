// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Dedicated x64 kexec bootstrap.
//!
//! The bootstrap is the incoming image's boot shim. It runs the same steps as
//! a host-driven restart to rebuild the kernel command line and device tree,
//! from the host device tree and persisted state the predecessor leaves in
//! place, and with the incoming image's static command line.

use crate::host_params::shim_params::IsolationType;
use crate::host_params::shim_params::ShimParams;
use arrayvec::ArrayString;
use core::fmt::Write;
use core::ops::Range;
use loader_defs::kexec::BootHandoff;
use loader_defs::kexec::KexecBootRecord;
use loader_defs::kexec::MAX_SIDECAR_PLAN_CHUNKS;
use loader_defs::kexec::PhysicalRange;
use loader_defs::kexec::SidecarPlan;
use loader_defs::kexec::SidecarRecord;
use memory_range::MemoryRange;
use sidecar_defs::NUM_CPUS_SUPPORTED_FOR_PER_CPU_STATE;
use sidecar_defs::SidecarNodeParams;
use sidecar_defs::SidecarParams;

const MAX_BOOT_CPUS_WIDTH: usize = 1024;
const LARGE_PAGE: u64 = 2 * 1024 * 1024;

/// Assign fresh sidecar nodes from the staged plan and the post-save record.
///
/// Chunks whose non-base CPUs all need Linux, or that this sidecar cannot fit,
/// stay with Linux. Without a valid record no chunk starts.
fn assign_sidecar(
    plan: &SidecarPlan,
    record: Option<&SidecarRecord>,
    params: &mut SidecarParams,
) -> [bool; MAX_SIDECAR_PLAN_CHUNKS] {
    let mut started = [false; MAX_SIDECAR_PLAN_CHUNKS];
    params.node_count = 0;
    params.initial_state.per_cpu_state_specified = false;
    params.initial_state.sidecar_starts_cpu.fill(true);
    let Some(record) = record.filter(|record| record.validate(plan.cpu_count)) else {
        return started;
    };
    if record.any_kernel_cpu() {
        if plan.cpu_count as usize > NUM_CPUS_SUPPORTED_FOR_PER_CPU_STATE {
            return started;
        }
        params.initial_state.per_cpu_state_specified = true;
        for (cpu, starts) in params.initial_state.sidecar_starts_cpu[..plan.cpu_count as usize]
            .iter_mut()
            .enumerate()
        {
            *starts = !record.kernel_cpu(cpu as u32);
        }
    }
    for (started, chunk) in started.iter_mut().zip(plan.chunks()) {
        let fits = chunk.vp_count <= 32
            && sidecar_defs::required_memory(chunk.vp_count) as u64 <= chunk.arena_size;
        let has_sidecar_cpu =
            (1..chunk.vp_count).any(|index| !record.kernel_cpu(chunk.base_vp + index));
        if !fits || !has_sidecar_cpu {
            continue;
        }
        params.nodes[params.node_count as usize] = SidecarNodeParams {
            memory_base: plan.region_base + chunk.arena_offset,
            memory_size: chunk.arena_size,
            base_vp: chunk.base_vp,
            vp_count: chunk.vp_count,
        };
        params.node_count += 1;
        if params.initial_state.per_cpu_state_specified {
            params.initial_state.sidecar_starts_cpu[chunk.base_vp as usize] = false;
        }
        *started = true;
    }
    started
}

/// Format the CPUs Linux must start as a range list.
fn boot_cpus(
    plan: &SidecarPlan,
    params: &SidecarParams,
) -> Option<ArrayString<MAX_BOOT_CPUS_WIDTH>> {
    let sidecar_cpu = |cpu: u32| {
        params.nodes[..params.node_count as usize]
            .iter()
            .any(|node| {
                cpu > node.base_vp
                    && cpu < node.base_vp + node.vp_count
                    && (!params.initial_state.per_cpu_state_specified
                        || params.initial_state.sidecar_starts_cpu[cpu as usize])
            })
    };
    let mut list = ArrayString::new();
    let mut cpu = 0;
    let mut separator = "";
    while cpu < plan.cpu_count {
        if sidecar_cpu(cpu) {
            cpu += 1;
            continue;
        }
        let start = cpu;
        while cpu + 1 < plan.cpu_count && !sidecar_cpu(cpu + 1) {
            cpu += 1;
        }
        let result = if start == cpu {
            write!(list, "{separator}{start}")
        } else {
            write!(list, "{separator}{start}-{cpu}")
        };
        result.ok()?;
        separator = ",";
        cpu += 1;
    }
    (list.len() <= plan.boot_cpus_width as usize).then_some(list)
}

/// Boot shim parameters for the predecessor's VTL2 layout, with the incoming
/// image's static command line at `cmdline_base`.
fn kexec_shim_params(
    record: &KexecBootRecord,
    kernel_entry: u64,
    cmdline_base: u64,
    heap: MemoryRange,
    initrd: Range<u64>,
) -> ShimParams {
    let range = |range: PhysicalRange| MemoryRange::new(range.base..range.base + range.size);
    ShimParams {
        kernel_entry_address: kernel_entry,
        cmdline_base,
        initrd_base: initrd.start,
        initrd_size: initrd.end - initrd.start,
        // The predecessor checked the initrd against the incoming image's CRC
        // before it stopped the VM.
        initrd_crc: 0,
        memory_start_address: record.memory.base,
        memory_size: record.memory.size,
        parameter_region_start: record.parameter_region.base,
        parameter_region_size: record.parameter_region.size,
        vtl2_reserved_region_start: record.vtl2_reserved_region.base,
        vtl2_reserved_region_size: record.vtl2_reserved_region.size,
        isolation_type: IsolationType::None,
        sidecar_entry_address: 0,
        sidecar_base: record.sidecar_image.base,
        sidecar_size: record.sidecar_image.size,
        used: range(record.used),
        bounce_buffer: None,
        log_buffer: range(record.log_buffer),
        heap,
        persisted_state: range(record.persisted_state),
        kexec_boot: true,
    }
}

/// Base VP, VP count, region offset and size of every planned node.
fn layout_chunks(plan: &SidecarPlan) -> impl Iterator<Item = [u64; 4]> + '_ {
    plan.chunks().iter().map(|chunk| {
        [
            chunk.base_vp.into(),
            chunk.vp_count.into(),
            chunk.arena_offset,
            chunk.arena_size,
        ]
    })
}

/// Returns the 2 MiB aligned span covering `range`.
fn large_page_span(range: PhysicalRange) -> Range<u64> {
    range.base & !(LARGE_PAGE - 1)..(range.base + range.size).next_multiple_of(LARGE_PAGE)
}

#[derive(Debug, PartialEq, Eq)]
enum InvalidParams {
    NodeCount,
    CpuRange,
    MemoryRange,
    KernelBaseCpu,
    EmptyNode,
}

fn validate_sidecar_params(
    handoff: &BootHandoff,
    params: &SidecarParams,
) -> Result<(), InvalidParams> {
    let node_count = params.node_count as usize;
    if node_count == 0 || node_count > params.nodes.len() {
        return Err(InvalidParams::NodeCount);
    }
    let runtime = handoff
        .runtime
        .checked_range()
        .ok_or(InvalidParams::MemoryRange)?;
    let mut previous_cpu_end = 0;
    for (index, node) in params.nodes[..node_count].iter().enumerate() {
        let cpu_end = node
            .base_vp
            .checked_add(node.vp_count)
            .ok_or(InvalidParams::CpuRange)?;
        if !(2..=32).contains(&node.vp_count) || node.base_vp < previous_cpu_end {
            return Err(InvalidParams::CpuRange);
        }
        previous_cpu_end = cpu_end;
        let memory_end = node
            .memory_base
            .checked_add(node.memory_size)
            .ok_or(InvalidParams::MemoryRange)?;
        if !node
            .memory_base
            .is_multiple_of(sidecar_defs::PAGE_SIZE as u64)
            || !node
                .memory_size
                .is_multiple_of(sidecar_defs::PAGE_SIZE as u64)
            || node.memory_size < sidecar_defs::required_memory(node.vp_count) as u64
            || node.memory_base < runtime.start
            || memory_end > runtime.end
        {
            return Err(InvalidParams::MemoryRange);
        }
        for earlier in &params.nodes[..index] {
            if node.memory_base < earlier.memory_base + earlier.memory_size
                && earlier.memory_base < memory_end
            {
                return Err(InvalidParams::MemoryRange);
            }
        }
        if params.initial_state.per_cpu_state_specified {
            let starts = params
                .initial_state
                .sidecar_starts_cpu
                .get(node.base_vp as usize..cpu_end as usize)
                .ok_or(InvalidParams::CpuRange)?;
            if starts[0] {
                return Err(InvalidParams::KernelBaseCpu);
            }
            if !starts[1..].iter().any(|&starts| starts) {
                return Err(InvalidParams::EmptyNode);
            }
        }
    }
    Ok(())
}

#[cfg(minimal_rt)]
fn fail(tag: [u8; 8], message: &str) -> ! {
    minimal_rt::enlightened_panic::enable_enlightened_panic();
    minimal_rt::enlightened_panic::report_message(tag, message, |address| Some(address as usize));
    minimal_rt::arch::fault()
}

/// Enter a composite image using the ordinary Linux ELF boot argument.
///
/// Runs the boot shim's host-driven restart steps in the predecessor's VTL2
/// layout, then enters Linux with kexec's boot parameters, whose memory map,
/// command line and device tree are replaced.
///
/// # Safety
/// The composite image and Linux boot parameters must be valid writable identity
/// mappings. The first image region contains a validated layout and zeroed scratch.
/// The predecessor's VPs and DMA must no longer access memory outside the ranges
/// its boot record and persisted state keep reserved.
#[cfg(minimal_rt)]
pub unsafe fn start_composite(boot_params: u64) -> ! {
    use crate::BootPartition;
    use crate::BuildKernelCommandLineParams;
    use crate::StepTimes;
    use crate::hypercall::hvcall;
    use crate::memory::AddressSpaceManager;
    use crate::single_threaded::OffStackRef;
    use crate::single_threaded::off_stack;
    use arrayvec::ArrayVec;
    use loader_defs::kexec::BOOT_RECORD_OFFSET;
    use loader_defs::kexec::COMMAND_LINE_OFFSET;
    use loader_defs::kexec::COMPOSITE_ALIGNMENT;
    use loader_defs::kexec::CompositeHeader;
    use loader_defs::kexec::HEAP_OFFSET;
    use loader_defs::kexec::HEAP_SIZE;
    use loader_defs::kexec::PAGE_ALIGNMENT;
    use loader_defs::linux::boot_params as BootParams;

    let entry_time = minimal_rt::reftime::reference_time();
    minimal_rt::enlightened_panic::enable_enlightened_panic();
    unsafe extern "C" {
        static __ehdr_start: u8;
        static _end: u8;
    }
    let image_base = core::ptr::addr_of!(__ehdr_start) as u64;
    let image_end = core::ptr::addr_of!(_end) as u64;
    let Some(base) = image_base.checked_sub(COMPOSITE_ALIGNMENT) else {
        fail(*b"KXBASE01", "kexec bootstrap: composite base underflow");
    };
    if base == 0 || !base.is_multiple_of(COMPOSITE_ALIGNMENT) {
        fail(
            *b"KXBASE02",
            "kexec bootstrap: invalid composite base alignment",
        );
    }
    // SAFETY: the bootstrap has a fixed offset from the mapped layout region.
    let layout = unsafe { (base as *const CompositeHeader).read() };
    let Some(mut handoff) = layout.relocate(base, boot_params) else {
        fail(
            *b"KXLAYOUT",
            "kexec bootstrap: invalid composite layout or boot-parameter range",
        );
    };
    if image_base != handoff.bootstrap.base
        || image_end > handoff.bootstrap.base + handoff.bootstrap.size
    {
        fail(
            *b"KXIMAGE0",
            "kexec bootstrap: loaded image bounds do not match handoff",
        );
    }
    let boot_params_ptr = handoff.boot_params as *mut BootParams;
    // SAFETY: kexec maps the boot parameters validated by `relocate`.
    let (type_of_loader, initrd) = unsafe {
        let hdr = &(*boot_params_ptr).hdr;
        let start =
            hdr.ramdisk_image.get() as u64 | ((*boot_params_ptr).ext_ramdisk_image as u64) << 32;
        let size =
            hdr.ramdisk_size.get() as u64 | ((*boot_params_ptr).ext_ramdisk_size as u64) << 32;
        (hdr.type_of_loader, start..start + size)
    };
    if type_of_loader >> 4 != 0x0d {
        fail(
            *b"KXLOADER",
            "kexec bootstrap: Linux boot parameters lack the kexec loader marker",
        );
    }

    // SAFETY: the record page lies in the composite metadata region.
    let record = unsafe { ((base + BOOT_RECORD_OFFSET) as *const KexecBootRecord).read() };
    let composite = base..base + layout.image_size;
    let params_page = handoff.boot_params..handoff.boot_params + PAGE_ALIGNMENT;
    let reserved = [
        record.parameter_region,
        record.log_buffer,
        record.persisted_state,
        record.vtl2_reserved_region,
        record.sidecar_image,
    ];
    if !record.validate()
        || reserved.iter().any(|range| {
            let range = range.base..range.base + range.size;
            [&composite, &params_page]
                .iter()
                .any(|other| range.start < other.end && other.start < range.end)
        })
    {
        fail(*b"KXBOOT00", "kexec bootstrap: invalid boot record");
    }

    // Kexec only identity maps RAM and the loaded segments, not the reserved
    // regions the boot shim reads and writes.
    let mut scratch = PageTableScratch {
        next: base + loader_defs::kexec::PAGE_TABLE_SCRATCH_OFFSET,
        end: base
            + loader_defs::kexec::PAGE_TABLE_SCRATCH_OFFSET
            + loader_defs::kexec::PAGE_TABLE_SCRATCH_PAGES * PAGE_ALIGNMENT,
    };
    for range in [
        record.parameter_region,
        record.log_buffer,
        record.persisted_state,
    ] {
        // SAFETY: the predecessor reserved these regions for the boot shim,
        // and identity mapping them does not change any existing translation.
        if !unsafe { identity_map(large_page_span(range), &mut scratch) } {
            fail(
                *b"KXMAP001",
                "kexec bootstrap: cannot map boot shim regions",
            );
        }
    }

    let p = kexec_shim_params(
        &record,
        handoff.kernel_entry,
        base + COMMAND_LINE_OFFSET,
        MemoryRange::new(base + HEAP_OFFSET..base + HEAP_OFFSET + HEAP_SIZE),
        initrd.clone(),
    );

    crate::init_logging(&p);
    log::info!("openhcl_boot: kexec bootstrap");

    // Reset the hypercall interface the predecessor's kernel left behind.
    crate::arch::hypercall::uninitialize();
    hvcall().initialize();

    // INSTRUMENTATION: time each shim step between the boot_times endpoints.
    let mut step_times = StepTimes::new();
    step_times.push(("start", Some(entry_time)));

    let address_space = crate::boot_address_space();
    let BootPartition {
        partition_info,
        can_trust_host,
        is_confidential_debug,
    } = crate::read_partition(&p, address_space, &mut step_times);

    // SAFETY: the plan and composite were staged together, and the plan's
    // region is reserved for this boot.
    let plan =
        unsafe { kexec_sidecar_plan(base, layout.image_size, &handoff, &record, &mut scratch) };
    // Describe every planned node to the next kexec, even if this boot starts
    // none of them, so later restarts can use them again.
    let kexec_sidecar = plan.map(|plan| {
        let chunks = OffStackRef::leak(off_stack!(
            ArrayVec<[u64; 4], MAX_SIDECAR_PLAN_CHUNKS>,
            ArrayVec::new_const()
        ));
        chunks.clear();
        chunks.extend(layout_chunks(plan));
        crate::sidecar::KexecSidecarRegions {
            regions: record
                .kexec_sidecar_regions
                .map(|r| MemoryRange::new(r.base..r.base + r.size)),
            image_size: plan.image_size,
            cpu_count: plan.cpu_count,
            chunks,
        }
    });
    // SAFETY: as above.
    let sidecar = plan
        .and_then(|plan| unsafe { start_kexec_sidecar(plan, base, &mut handoff, partition_info) });
    step_times.push(("sidecar", Some(minimal_rt::reftime::reference_time())));

    // Rebind address_space as no longer mutable.
    let address_space: &AddressSpaceManager = address_space;

    let cmdline = crate::kernel_cmdline();
    crate::build_kernel_command_line(BuildKernelCommandLineParams {
        params: &p,
        cmdline,
        partition_info,
        can_trust_host,
        is_confidential_debug,
        sidecar: sidecar.as_ref(),
        vtl2_pool_supported: address_space.has_vtl2_pool(),
        usable_vtl2_ram: address_space.usable_vtl2_ram(),
    })
    .unwrap();
    step_times.push(("cmdline", Some(minimal_rt::reftime::reference_time())));

    // Keep kexec's boot parameters, including its initrd, KHO and RNG seed
    // setup data, but replace the memory map, command line and device tree.
    let fdt = crate::kernel_fdt();
    let e820_ext = crate::x86_boot::e820_ext();
    {
        // SAFETY: the boot parameters are mapped, validated by `relocate`, and
        // not otherwise referenced while they are updated.
        let boot_params = unsafe { &mut *boot_params_ptr };
        let used_ext = crate::x86_boot::build_e820_map(boot_params, e820_ext, address_space)
            .expect("building e820 map must succeed");
        let mut head = boot_params.hdr.setup_data.get();
        if used_ext {
            e820_ext.header.ty = loader_defs::linux::SETUP_E820_EXT;
            e820_ext.header.next = head;
            head = core::ptr::from_ref(&e820_ext.header) as u64;
        }
        fdt.header.next = head;
        boot_params.hdr.setup_data = (core::ptr::from_ref(&fdt.header) as u64).into();
        let cmd_line_addr = cmdline.as_ptr() as u64;
        boot_params.hdr.cmd_line_ptr = (cmd_line_addr as u32).into();
        boot_params.ext_cmd_line_ptr = (cmd_line_addr >> 32) as u32;
    }

    // Compute the ending boot time. This has to be before writing to device
    // tree, so this is as late as we can do it.
    let boot_times = crate::dt::BootTimes {
        start: entry_time,
        end: minimal_rt::reftime::reference_time(),
    };
    step_times.push(("boot_params", Some(boot_times.end)));
    crate::log_step_times(&step_times, p.initrd_size);

    crate::write_kernel_dt(
        &mut fdt.data,
        &p,
        partition_info,
        address_space,
        initrd,
        cmdline,
        sidecar.as_ref(),
        kexec_sidecar.as_ref(),
        Some(boot_times),
    );

    crate::exit_boot_shim(&p);

    // SAFETY: the verified Linux entry uses the existing x64 boot-shim ABI.
    let kernel_entry: extern "C" fn(u64, &BootParams) -> ! =
        unsafe { core::mem::transmute(handoff.kernel_entry) };
    // SAFETY: the boot parameters are mapped and no longer mutated.
    kernel_entry(0, unsafe { &*boot_params_ptr })
}

/// Allocates zeroed page-table pages from the composite metadata region.
#[cfg(minimal_rt)]
struct PageTableScratch {
    next: u64,
    end: u64,
}

#[cfg(minimal_rt)]
impl PageTableScratch {
    fn allocate(&mut self) -> Option<*mut u64> {
        if self.next >= self.end {
            return None;
        }
        let page = self.next as *mut u64;
        self.next += 4096;
        // SAFETY: the scratch pages are reserved bootstrap metadata.
        unsafe { core::ptr::write_bytes(page, 0, 512) };
        Some(page)
    }
}

/// Identity map `range` with 2 MiB pages in the active page tables.
///
/// Kexec only maps RAM and the loaded segments, not reserved regions.
///
/// # Safety
/// `range` must be 2 MiB aligned and owned by this boot. The active page tables
/// must be identity mapped, as kexec's are.
#[cfg(minimal_rt)]
unsafe fn identity_map(range: Range<u64>, scratch: &mut PageTableScratch) -> bool {
    const PRESENT: u64 = 1;
    const WRITABLE: u64 = 1 << 1;
    const LARGE: u64 = 1 << 7;
    const ADDRESS: u64 = 0x000f_ffff_ffff_f000;
    let (cr3, cr4): (u64, u64);
    // SAFETY: reading control registers has no side effects.
    unsafe {
        core::arch::asm!("mov {}, cr3", out(reg) cr3);
        core::arch::asm!("mov {}, cr4", out(reg) cr4);
    }
    if cr4 & x86defs::X64_CR4_LA57 != 0 || !range.start.is_multiple_of(LARGE_PAGE) {
        return false;
    }
    let mut next_table = |entry: *mut u64| -> Option<*mut u64> {
        // SAFETY: entries point into identity-mapped page-table pages.
        let value = unsafe { entry.read_volatile() };
        if value & PRESENT != 0 {
            return Some((value & ADDRESS) as *mut u64);
        }
        let table = scratch.allocate()?;
        // SAFETY: as above.
        unsafe { entry.write_volatile(table as u64 | PRESENT | WRITABLE) };
        Some(table)
    };
    let pml4 = (cr3 & ADDRESS) as *mut u64;
    let mut address = range.start;
    while address < range.end {
        let index = |shift: u32| ((address >> shift) & 511) as usize;
        // SAFETY: CR3 and every table entry reference identity-mapped tables.
        unsafe {
            let Some(pdpt) = next_table(pml4.add(index(39))) else {
                return false;
            };
            let pdpte = pdpt.add(index(30));
            if pdpte.read_volatile() & (PRESENT | LARGE) == PRESENT | LARGE {
                address = (address | ((1 << 30) - 1)) + 1;
                continue;
            }
            let Some(pd) = next_table(pdpte) else {
                return false;
            };
            pd.add(index(21))
                .write_volatile(address | PRESENT | WRITABLE | LARGE);
            core::arch::asm!("invlpg [{}]", in(reg) address);
        }
        address += LARGE_PAGE;
    }
    true
}

/// Validate and map the staged sidecar plan, which targets the reserved kexec
/// region the running sidecar does not use.
///
/// Returns `None` if the predecessor reserved no kexec sidecar regions.
///
/// # Safety
/// `base` must be the loaded composite with `image_size` bytes, and `handoff`
/// must describe it. The plan region must be reserved for this boot.
#[cfg(minimal_rt)]
unsafe fn kexec_sidecar_plan(
    base: u64,
    image_size: u64,
    handoff: &BootHandoff,
    record: &KexecBootRecord,
    scratch: &mut PageTableScratch,
) -> Option<&'static SidecarPlan> {
    use loader_defs::kexec::PAGE_ALIGNMENT;
    use loader_defs::kexec::SIDECAR_PLAN_OFFSET;

    // SAFETY: the plan page lies in the zero-initialized metadata region.
    let plan = unsafe { &*((base + SIDECAR_PLAN_OFFSET) as *const SidecarPlan) };
    if plan.magic == 0 {
        log::info!("sidecar: no reserved kexec region");
        return None;
    }
    let region = plan.region_base..plan.region_base + plan.region_size;
    let overlaps = |start: u64, len: u64| start < region.end && region.start < start + len;
    let planned_region = record
        .kexec_sidecar_regions
        .iter()
        .any(|r| r.base == plan.region_base && r.size == plan.region_size);
    if !plan.validate()
        || !planned_region
        || overlaps(base, image_size)
        || overlaps(handoff.boot_params, PAGE_ALIGNMENT)
    {
        fail(*b"KXPLAN00", "kexec bootstrap: invalid sidecar plan");
    }
    // SAFETY: the plan region is 2 MiB aligned, reserved, and not in use.
    if !unsafe { identity_map(region, scratch) } {
        fail(*b"KXMAP000", "kexec bootstrap: cannot map sidecar region");
    }
    Some(plan)
}

/// Start the incoming sidecar in the plan's region, on the CPUs the
/// predecessor's record leaves to it.
///
/// Returns `None`, leaving every CPU to Linux, if sidecar is disabled or nothing
/// can start.
///
/// # Safety
/// `plan` must come from [`kexec_sidecar_plan`] for the composite at `base`,
/// which `handoff` describes.
#[cfg(minimal_rt)]
unsafe fn start_kexec_sidecar(
    plan: &SidecarPlan,
    base: u64,
    handoff: &mut BootHandoff,
    partition_info: &crate::host_params::PartitionInfo,
) -> Option<crate::sidecar::SidecarConfig<'static>> {
    use crate::cmdline::SidecarOptions;
    use crate::sidecar::SidecarConfig;
    use crate::single_threaded::OffStackRef;
    use crate::single_threaded::off_stack;
    use loader_defs::kexec::PAGE_ALIGNMENT;
    use sidecar_defs::SidecarOutput;

    let record_address = plan.region_base + plan.record_offset;
    // SAFETY: the record page is inside the mapped plan region.
    let cpu_record = unsafe { (record_address as *const SidecarRecord).read() };
    // SAFETY: as above; a stale record must not be reused by a later boot.
    unsafe { (record_address as *mut u64).write_volatile(0) };

    let enable_logging = match partition_info.boot_options.sidecar {
        SidecarOptions::Enabled { enable_logging, .. } => enable_logging,
        SidecarOptions::DisabledCommandLine => {
            log::info!("sidecar: disabled via command line");
            return None;
        }
        SidecarOptions::DisabledServicing => {
            log::info!("sidecar: disabled because this is a servicing restore");
            return None;
        }
    };
    if handoff.sidecar.size > plan.record_offset {
        log::warn!("sidecar: image does not fit the kexec region");
        return None;
    }

    // SAFETY: the parameter page is zeroed, page aligned bootstrap metadata.
    let params = unsafe { &mut *(handoff.sidecar_params as *mut SidecarParams) };
    assign_sidecar(plan, Some(&cpu_record), params);
    params.enable_logging = enable_logging;
    let node_count = params.node_count as usize;
    if node_count == 0 {
        log::info!("sidecar: no nodes have sidecar-started APs; disabling sidecar");
        return None;
    }
    let Some(list) = boot_cpus(plan, params) else {
        log::warn!("sidecar: boot_cpus list is too long; disabling sidecar");
        return None;
    };
    let boot_cpus_list = OffStackRef::leak(off_stack!(
        ArrayString<MAX_BOOT_CPUS_WIDTH>,
        ArrayString::new_const()
    ));
    *boot_cpus_list = list;

    // SAFETY: the incoming image fits before the record page, and the region
    // does not overlap the composite.
    unsafe {
        core::ptr::copy_nonoverlapping(
            handoff.sidecar.base as *const u8,
            plan.region_base as *mut u8,
            handoff.sidecar.size as usize,
        )
    };
    handoff.sidecar_entry = plan.region_base + (handoff.sidecar_entry - handoff.sidecar.base);
    handoff.sidecar.base = plan.region_base;
    handoff.runtime = PhysicalRange {
        base: plan.region_base + plan.image_size,
        size: plan.region_size - plan.image_size,
    };
    handoff.flags = 0;
    if !handoff.validate(base + PAGE_ALIGNMENT) || validate_sidecar_params(handoff, params).is_err()
    {
        fail(
            *b"KXCPUS00",
            "kexec bootstrap: invalid sidecar CPU or memory assignment",
        );
    }

    params.hypercall_page = crate::hypercall::hvcall().hypercall_page();
    // SAFETY: the output page is zeroed, page aligned bootstrap metadata.
    let output = unsafe { &mut *(handoff.sidecar_output as *mut SidecarOutput) };
    // SAFETY: the loader verified and relocated the incoming sidecar ELF; its
    // entry is inside the validated, reserved executable allocation.
    let sidecar_entry: extern "C" fn(&SidecarParams, &mut SidecarOutput) -> bool =
        unsafe { core::mem::transmute(handoff.sidecar_entry) };
    log::info!(
        "sidecar starting, {} nodes, {} cpus",
        node_count,
        plan.cpu_count
    );
    let start_reftime = minimal_rt::reftime::reference_time();
    if !sidecar_entry(params, output) {
        fail(
            *b"KXSTART0",
            "kexec bootstrap: sidecar initialization failed",
        );
    }
    let end_reftime = minimal_rt::reftime::reference_time();

    let params: &'static SidecarParams = params;
    let output: &'static SidecarOutput = output;
    let config = SidecarConfig {
        num_cpus: plan.cpu_count as usize,
        per_cpu_state: &params.initial_state,
        node_params: &params.nodes[..node_count],
        nodes: &output.nodes[..node_count],
        start_reftime,
        end_reftime,
        kexec: None,
        boot_cpus: Some(boot_cpus_list.as_str()),
    };
    log::info!(
        "sidecar: boot_cpus parameter: {}",
        config.kernel_command_line()
    );
    Some(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use loader_defs::kexec::SidecarPlanChunk;
    use sidecar_defs::SidecarNodeParams;
    use test_with_tracing::test;
    use zerocopy::FromZeros;

    fn fixture() -> (BootHandoff, SidecarParams) {
        let handoff = BootHandoff {
            magic: loader_defs::kexec::BOOT_ENTRY_MAGIC,
            version: BootHandoff::VERSION,
            header_size: size_of::<BootHandoff>() as u32,
            kernel: PhysicalRange {
                base: 0x200000,
                size: 0x200000,
            },
            kernel_entry: 0x200000,
            sidecar: PhysicalRange {
                base: 0x400000,
                size: 0x200000,
            },
            sidecar_entry: 0x400000,
            bootstrap: PhysicalRange {
                base: 0x600000,
                size: 0x200000,
            },
            runtime: PhysicalRange {
                base: 0x800000,
                size: 0x200000,
            },
            boot_params: 0x10000,
            sidecar_params: 0x11000,
            sidecar_output: 0x12000,
            flags: 0,
            reserved: 0,
        };
        let mut params = SidecarParams::new_zeroed();
        params.node_count = 2;
        for (index, node) in params.nodes[..2].iter_mut().enumerate() {
            *node = SidecarNodeParams {
                base_vp: index as u32 * 4,
                vp_count: 4,
                memory_base: handoff.runtime.base + index as u64 * 0x100000,
                memory_size: sidecar_defs::required_memory(4) as u64,
            };
        }
        (handoff, params)
    }

    #[test]
    fn kexec_sidecar_params_accept_default_and_excluded_cpus() {
        let (handoff, mut params) = fixture();
        assert_eq!(validate_sidecar_params(&handoff, &params), Ok(()));
        params.initial_state.per_cpu_state_specified = true;
        params.initial_state.sidecar_starts_cpu[2] = true;
        params.initial_state.sidecar_starts_cpu[7] = true;
        assert_eq!(validate_sidecar_params(&handoff, &params), Ok(()));
    }

    #[test]
    fn kexec_sidecar_params_reject_invalid_ownership() {
        for variant in 0..7 {
            let (handoff, mut params) = fixture();
            match variant {
                0 => params.node_count = 0,
                1 => params.node_count = params.nodes.len() as u32 + 1,
                2 => params.nodes[0].vp_count = 33,
                3 => params.nodes[1].base_vp = 1,
                4 => params.nodes[1].base_vp = u32::MAX,
                5 => {
                    params.initial_state.per_cpu_state_specified = true;
                    params.initial_state.sidecar_starts_cpu.fill(true);
                }
                _ => params.initial_state.per_cpu_state_specified = true,
            }
            assert!(
                validate_sidecar_params(&handoff, &params).is_err(),
                "variant {variant}"
            );
        }
    }

    #[test]
    fn kexec_sidecar_params_reject_invalid_memory() {
        for variant in 0..5 {
            let (handoff, mut params) = fixture();
            match variant {
                0 => params.nodes[0].memory_base += 1,
                1 => params.nodes[0].memory_base = handoff.sidecar.base,
                2 => params.nodes[0].memory_size -= 4096,
                3 => params.nodes[1].memory_base = params.nodes[0].memory_base,
                _ => params.nodes[1].memory_size = u64::MAX,
            }
            assert_eq!(
                validate_sidecar_params(&handoff, &params),
                Err(InvalidParams::MemoryRange)
            );
        }
    }

    fn plan_fixture() -> SidecarPlan {
        use loader_defs::kexec::SIDECAR_REGION_IMAGE_SIZE;
        let arena = sidecar_defs::required_memory(32) as u64;
        let mut plan = SidecarPlan::new_zeroed();
        plan.magic = SidecarPlan::MAGIC;
        plan.version = SidecarPlan::VERSION;
        plan.region_base = 0x4000_0000;
        plan.region_size = 0x40_0000;
        plan.image_size = SIDECAR_REGION_IMAGE_SIZE;
        plan.record_offset = SIDECAR_REGION_IMAGE_SIZE - 4096;
        plan.cpu_count = 64;
        plan.chunk_count = 2;
        plan.boot_cpus_width = 144;
        for (index, chunk) in plan.chunks[..2].iter_mut().enumerate() {
            *chunk = SidecarPlanChunk {
                base_vp: index as u32 * 32,
                vp_count: 32,
                arena_offset: SIDECAR_REGION_IMAGE_SIZE + index as u64 * arena,
                arena_size: arena,
                dt_reg_offset: 0x100,
                reserved: 0,
            };
        }
        assert!(plan.validate());
        plan
    }

    fn runtime_handoff(plan: &SidecarPlan) -> BootHandoff {
        let (mut handoff, _) = fixture();
        handoff.sidecar.base = plan.region_base;
        handoff.sidecar.size = 0x20000;
        handoff.sidecar_entry = plan.region_base;
        handoff.runtime = PhysicalRange {
            base: plan.region_base + plan.image_size,
            size: plan.region_size - plan.image_size,
        };
        handoff
    }

    fn assign(plan: &SidecarPlan, kernel_cpus: &[u32]) -> (SidecarParams, [bool; 128]) {
        let mut record = SidecarRecord::new(plan.cpu_count);
        for &cpu in kernel_cpus {
            assert!(record.set_kernel_cpu(cpu));
        }
        let mut params = SidecarParams::new_zeroed();
        let started = assign_sidecar(plan, Some(&record), &mut params);
        (params, started)
    }

    #[test]
    fn kexec_assigns_fresh_nodes_without_exclusions() {
        let plan = plan_fixture();
        let (params, started) = assign(&plan, &[]);
        assert_eq!(params.node_count, 2);
        assert!(started[0] && started[1] && !started[2]);
        assert!(!params.initial_state.per_cpu_state_specified);
        assert_eq!(
            params.nodes[1].memory_base,
            0x4000_0000 + plan.chunks[1].arena_offset
        );
        assert_eq!(boot_cpus(&plan, &params).unwrap().as_str(), "0,32");
        assert_eq!(
            validate_sidecar_params(&runtime_handoff(&plan), &params),
            Ok(())
        );
    }

    #[test]
    fn kexec_keeps_restored_interrupt_cpus_with_linux() {
        let plan = plan_fixture();
        let (params, started) = assign(&plan, &[5, 40, 41]);
        assert_eq!(params.node_count, 2);
        assert!(started[0] && started[1]);
        let starts = &params.initial_state.sidecar_starts_cpu;
        assert!(params.initial_state.per_cpu_state_specified);
        assert!(!starts[0] && !starts[5] && !starts[32] && !starts[40] && starts[6]);
        assert_eq!(boot_cpus(&plan, &params).unwrap().as_str(), "0,5,32,40-41");
        assert_eq!(
            validate_sidecar_params(&runtime_handoff(&plan), &params),
            Ok(())
        );

        let all_second: [u32; 31] = core::array::from_fn(|index| 33 + index as u32);
        let (params, started) = assign(&plan, &all_second);
        assert_eq!(params.node_count, 1);
        assert!(started[0] && !started[1]);
        assert_eq!(boot_cpus(&plan, &params).unwrap().as_str(), "0,32-63");
    }

    #[test]
    fn kexec_falls_back_to_linux_cpus() {
        let plan = plan_fixture();
        let mut params = SidecarParams::new_zeroed();
        assert!(!assign_sidecar(&plan, None, &mut params).contains(&true));
        assert_eq!(boot_cpus(&plan, &params).unwrap().as_str(), "0-63");
        let stale = SidecarRecord::new(63);
        assert!(!assign_sidecar(&plan, Some(&stale), &mut params).contains(&true));

        let mut small = plan;
        small.chunks[1].arena_size -= 4096;
        let (params, started) = assign(&small, &[]);
        assert_eq!(
            (params.node_count, started[0], started[1]),
            (1, true, false)
        );
        assert_eq!(boot_cpus(&small, &params).unwrap().as_str(), "0,32-63");

        let mut large = plan;
        large.cpu_count = NUM_CPUS_SUPPORTED_FOR_PER_CPU_STATE as u32 + 1;
        assert_eq!(assign(&large, &[]).0.node_count, 2);
        assert_eq!(assign(&large, &[1]).0.node_count, 0);

        let mut narrow = plan;
        narrow.boot_cpus_width = 3;
        assert!(boot_cpus(&narrow, &assign(&narrow, &[]).0).is_none());
    }

    fn record_fixture() -> KexecBootRecord {
        let range = |base, size| PhysicalRange { base, size };
        KexecBootRecord {
            magic: KexecBootRecord::MAGIC,
            version: KexecBootRecord::VERSION,
            header_size: size_of::<KexecBootRecord>() as u32,
            parameter_region: range(0xa00_0000, 0x16_9000),
            vtl2_reserved_region: range(0, 0),
            log_buffer: range(0xb10_0000, 0x1000),
            sidecar_image: range(0x900_0000, 0x2_0000),
            persisted_state: range(0x800_0000, 0x4_0000),
            used: range(0x800_0000, 0x400_0000),
            memory: range(0x800_0000, 0x1000_0000),
            kexec_sidecar_regions: [range(0, 0); 2],
            reserved: [0; 2],
        }
    }

    #[test]
    fn kexec_shim_params_use_predecessor_layout() {
        let record = record_fixture();
        assert!(record.validate());
        let heap = MemoryRange::new(0x2000_0000..0x2001_0000);
        let p = kexec_shim_params(
            &record,
            0x3000_0000,
            0x2000_1000,
            heap,
            0x4000_0000..0x4080_0000,
        );
        assert!(p.kexec_boot);
        assert_eq!(p.isolation_type, IsolationType::None);
        assert_eq!(p.cmdline_base, 0x2000_1000);
        assert_eq!(p.kernel_entry_address, 0x3000_0000);
        assert_eq!(p.initrd_size, 0x80_0000);
        assert_eq!(p.parameter_region_start, 0xa00_0000);
        assert_eq!(p.vtl2_reserved_region_size, 0);
        assert_eq!(p.sidecar_size, 0x2_0000);
        assert_eq!(p.used, MemoryRange::new(0x800_0000..0xc00_0000));
        assert_eq!(p.persisted_state, MemoryRange::new(0x800_0000..0x804_0000));
        assert_eq!(p.log_buffer, MemoryRange::new(0xb10_0000..0xb10_1000));
        assert_eq!(p.heap, heap);
        assert_eq!(p.memory_start_address, 0x800_0000);
        assert_eq!(p.dt_start(), 0xa02_8000);
    }

    #[test]
    fn kexec_maps_whole_large_pages() {
        let range = |base, size| PhysicalRange { base, size };
        assert_eq!(
            large_page_span(range(0x20_1000, 0x1000)),
            0x20_0000..0x40_0000
        );
        assert_eq!(
            large_page_span(range(0x3f_f000, 0x2000)),
            0x20_0000..0x60_0000
        );
        assert_eq!(
            large_page_span(range(0x40_0000, 0x20_0000)),
            0x40_0000..0x60_0000
        );
    }

    #[test]
    fn kexec_layout_keeps_every_planned_node() {
        let plan = plan_fixture();
        let arena = sidecar_defs::required_memory(32) as u64;
        let offset = loader_defs::kexec::SIDECAR_REGION_IMAGE_SIZE;
        assert_eq!(
            layout_chunks(&plan).collect::<Vec<_>>(),
            [[0, 32, offset, arena], [32, 32, offset + arena, arena]]
        );
        // A node this boot does not start stays in the layout.
        let all_second: [u32; 31] = core::array::from_fn(|index| 33 + index as u32);
        let (params, _) = assign(&plan, &all_second);
        assert_eq!(params.node_count, 1);
        assert_eq!(layout_chunks(&plan).count(), 2);
    }

    #[test]
    fn kexec_marker_survives_linux_command_line_limit() {
        // x64 Linux keeps only the first 2047 bytes of the command line.
        const LINUX_COMMAND_LINE_SIZE: usize = 2048;
        let record = record_fixture();
        let p = kexec_shim_params(
            &record,
            0x3000_0000,
            0x2000_1000,
            MemoryRange::new(0x2000_0000..0x2001_0000),
            0x4000_0000..0x4080_0000,
        );
        let mut partition_info = Box::new(crate::host_params::PartitionInfo::new());
        partition_info.cmdline.push_str(&"x".repeat(3000));
        let mut cmdline = Box::new(ArrayString::<{ crate::host_params::COMMAND_LINE_SIZE }>::new());
        crate::build_kernel_command_line(crate::BuildKernelCommandLineParams {
            params: &p,
            cmdline: &mut cmdline,
            partition_info: &partition_info,
            can_trust_host: true,
            is_confidential_debug: false,
            sidecar: None,
            vtl2_pool_supported: false,
            // Include the KHO options, which come before the marker.
            usable_vtl2_ram: 1 << 30,
        })
        .unwrap();
        let marker = "OPENHCL_KEXEC_SERVICING=1 ";
        let position = cmdline.find(marker).unwrap();
        assert!(position + marker.len() < LINUX_COMMAND_LINE_SIZE);
        assert_eq!(cmdline.matches("OPENHCL_KEXEC_SERVICING").count(), 1);
    }

    #[test]
    fn kho_is_enabled_only_for_large_non_isolated_vtl2() {
        let record = record_fixture();
        let mut p = kexec_shim_params(
            &record,
            0x3000_0000,
            0x2000_1000,
            MemoryRange::new(0x2000_0000..0x2001_0000),
            0x4000_0000..0x4080_0000,
        );
        let partition_info = Box::new(crate::host_params::PartitionInfo::new());
        let mut kho = |isolation_type, usable_vtl2_ram| {
            p.isolation_type = isolation_type;
            let mut cmdline =
                Box::new(ArrayString::<{ crate::host_params::COMMAND_LINE_SIZE }>::new());
            crate::build_kernel_command_line(crate::BuildKernelCommandLineParams {
                params: &p,
                cmdline: &mut cmdline,
                partition_info: &partition_info,
                can_trust_host: true,
                is_confidential_debug: false,
                sidecar: None,
                vtl2_pool_supported: false,
                usable_vtl2_ram,
            })
            .unwrap();
            let on = cmdline.contains("kho=on kho_scratch=0,64M,0 ");
            assert_eq!(on, cmdline.contains("kho"));
            on
        };
        const MIB: u64 = 1024 * 1024;
        assert_eq!(
            kho(IsolationType::None, 256 * MIB),
            cfg!(target_arch = "x86_64")
        );
        assert!(!kho(IsolationType::None, 256 * MIB - 1));
        assert!(!kho(IsolationType::Vbs, 1024 * MIB));
        assert!(!kho(IsolationType::Snp, 1024 * MIB));
        assert!(!kho(IsolationType::Tdx, 1024 * MIB));
    }
}
