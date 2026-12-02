## Sidecar Across Kexec Compared With Host Servicing

How guest-driven kexec starts a fresh sidecar from the incoming IGVM, step by
step, and how host-driven servicing does the same thing.

The core difference is who does the work:

- **Host servicing:** the host resets VTL2, reloads the whole IGVM into VTL2
  memory, and runs `openhcl_boot` from scratch.
- **Kexec:** VTL2 does everything itself while the old kernel and the old
  sidecar are still running.

**Where the code lives**

- OpenVMM: `68af7fe38` (sidecar prepare/cancel ioctls), `a411fdfd3` (kexec
  payload in the IGVM), `50e6c6261` (composite ELF and bootstrap), and
  `66039f3a2` (fresh sidecar across kexec).
- OHCL kernel: `61798c1c6ff2` (sidecar CPU ownership across kexec),
  `8ad56701ea01` (ELF vmlinux for `kexec_file_load`), and `1cb59869ad9e`
  (clean stale VTL state after kexec).

### Steps

| # | Step | Kexec | Host servicing |
|---|---|---|---|
| 0 | Prepare memory at every boot | `openhcl_boot` reserves two spare sidecar regions and records them in an `openhcl-kexec-sidecar` device-tree node (`regions`, `chunks`, `cpu-count`, `image-size`). Each kexec uses whichever region the running sidecar isn't using, so the new sidecar never overwrites memory an old one may still be using. | Not needed: the host wipes and reloads VTL2 memory. |
| 1 | Put sidecar in the image | `igvmfilegen` stores the raw vmlinux, the sidecar ELF and `openhcl_boot` (used as the bootstrap) as measured IGVM data, described by `KexecPayloadDescriptorV3` (V2 adds the sidecar, V3 the bootstrap). | The sidecar is part of the normal IGVM layout (`sidecar-kernel` pages); the boot shim parameters give its entry point and size. |
| 2 | Get the image into VTL2 | The host sends the whole IGVM (up to 128 MiB) over the GET channel as a `GuestDrivenServicingRequest`. | The host loads the IGVM pages straight into VTL2 memory. |
| 3 | Extract the binaries (before VM stop) | `extract_payload` parses the IGVM, finds the descriptor, rebuilds the exact kernel, initrd, sidecar and bootstrap bytes, and validates the ELFs. | Nothing to extract. |
| 4 | Plan the new sidecar (before VM stop) | `plan_sidecar` reads `/sys/firmware/fdt`: it picks the free region, each node's memory, and where each sidecar node's `reg` value sits in the device tree, and stores this in a `SidecarPlan`. The command line gets placeholders: `boot_cpus=0-63` padded with spaces, and an empty `OPENHCL_KEXEC_BOOTSTRAP_TIMES=` value. | `openhcl_boot` plans the nodes at boot from the host device tree. |
| 5 | Build and load the image (before VM stop) | A composite ELF with 4 loadable segments (metadata page with the plan and page-table scratch, bootstrap, sidecar, Linux), entering at the bootstrap. Loaded with `kexec_file_load(..., FORCE_DTB)`, which needs the ELF vmlinux kernel support. With KHO, the segments go into scratch memory and the checksum is skipped. | The host's IGVM loader. |
| 6 | Stop and save | Same code as servicing (`handle_servicing_inner`): stop, save, NVMe keepalive, persisted info. | Same. |
| 7 | Tell the next boot which CPUs need Linux | After save, the CPUs with restored NVMe interrupts or outstanding I/O go into a `SidecarRecord` in the target region. | The same CPU lists go into the boot shim's persisted state; `openhcl_boot` reads them back as `sidecar_cpu_overrides`. |
| 8 | Hand the CPUs over | The `prepare_kexec` ioctl checks every sidecar CPU is idle, blocks new sidecar operations and CPU moves, and clears the response vector. It also makes the kexec stop interrupt go only to Linux CPUs, so the old sidecar CPUs stay idle where they are. Then it checks the online-CPU mask is unchanged and calls `kexec_reboot`. On failure, `cancel_kexec` undoes all of this. | Not needed: the host resets every VTL2 CPU. |
| 9 | Jump | The old kernel shuts down, copies the segments into place, and jumps to the bootstrap. | The host starts the boot shim. |
| 10 | Start the new sidecar | The bootstrap (`start_composite`): maps the target region and reads, then clears, the record; finds the device tree kexec carried over; assigns nodes with the same rules as `start_sidecar` (including the record's per-CPU exclusions); writes the real `boot_cpus=` list into the placeholder; zeroes the control pages of nodes it doesn't start; copies the new sidecar into the region; re-initializes hypercalls and calls the sidecar entry with the same interface as the boot shim. | `start_sidecar` in a full `openhcl_boot` run allocates node memory and calls the same sidecar entry. |
| 11 | Clean the CPUs | The sidecar turns off state an older kernel may have left enabled on each CPU: VP assist page, SynIC pages, timers, interrupt sources and register page. The kernel's `hv_vtl` cleans the same kind of state for kexec boots. | Not needed: CPUs start from reset. The sidecar clean-up only acts on state that is still enabled, so it does nothing here. |
| 12 | Point Linux at the new sidecar | The bootstrap rewrites the sidecar nodes' `reg` values in the carried-over device tree to the new control and shared pages. | `openhcl_boot` builds a new device tree with the sidecar nodes. |
| 13 | Start Linux and use the sidecar | Linux starts the CPUs in `boot_cpus`. The `mshv_vtl_sidecar` driver checks the existing control block (CPUs idle, ownership matches) and brings the base CPU online if needed. OpenVMM restores the VM, and CPUs move into Linux on their first exit. | Same driver and the same on-demand CPU moves. |

### What the logs confirm

From the 2026-10-21 cold boot and kexec captures (OpenVMM `aa5a0a499`, kernel
built 2026-10-21 19:50):

- After kexec, the sidecar runs from the new region: its control page is at
  `0x40a880000`, inside the reserved `0x40a800000-0x40ac00000`. At cold boot
  the control pages were at `0x40a4ae000` and `0x40a64f000`, in memory the
  boot shim allocated.
- `boot_cpus=0,32` was patched in place, and a CPU was later moved over by a
  guest exit.

One detail is not confirmed from the source: why `HvCallStartVirtualProcessor`
succeeds for CPUs left idle in the old sidecar (and for CPU 32, stopped by the
old kernel). That depends on hypervisor behaviour, but the successful kexec
shows it works.

### Sidecar log lines after resume

Sidecar CPUs move into Linux only on their first exit to VTL2 (an MSR, I/O
port, MMIO or CPUID access the guest makes). Each move logs `sidecar exit
reason=...`, `onlining sidecar VP`, `removing from sidecar` and
`smpboot: Booting ... Processor N` once for that CPU. How many appear depends
on guest activity, not on the servicing path:

- **Cold boot:** the guest OS starts every CPU and each reads MSR 0x140, so
  all 62 sidecar CPUs move over.
- **Host servicing capture:** the guest was doing COM1 serial I/O, so 24 CPUs
  moved over within 7.4 s of resume.
- **Kexec capture:** the guest was nearly idle, so only one CPU moved over
  (port 0x28), 9.7 s after resume.

These moves happen after the VM resumes, so they are outside `blackout_time`
in both paths.

### Failure handling

Both paths fall back safely:

- **Kexec:** if anything fails before the jump, the VM keeps running and the
  sidecar is restored with `cancel_kexec`. In the bootstrap, a missing record,
  an over-long CPU list or a sidecar that doesn't fit leaves every CPU with
  Linux (`boot_cpus=0-63`).
- **Host servicing:** turns sidecar off (`DisabledServicing`) if the CPU
  exclusions don't fit.
