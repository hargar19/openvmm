# Kexec: Suggested Changes from the 2026-11-30 Review

This document lists the changes suggested during the 2026-11-30 review of the
kexec work. Nothing here is implemented yet.

| Repo | Branch |
|---|---|
| OpenVMM | `user/hargar/kexec-2026-6.18-igvm-clean` |
| OHCL Linux kernel | `user/hargar/kexec-2026-6.18` |

**Priority:**

- **P0:** needed before host servicing can be removed, or for correctness.
- **P1:** clean up before sharing or upstreaming the series.
- **P2:** nice to have, or upstream polish.

Kernel paths are relative to the kernel checkout,
`../../OHCL-Linux-Kernel/`. OpenVMM paths are relative to the OpenVMM root.

## Summary

| ID | Repo | Change | Priority | Effort | Blackout impact |
|---|---|---|---|---|---|
| K1 | Kernel | Remove the sidecar kexec cancel ioctl | P1 | Small | None |
| K2 | Kernel | Tear down stale VTL state in the old kernel | P1 | Small–medium | None (microseconds) |
| K3 | Kernel | Split the sidecar ownership commit; return `-ENODEV` for unused nodes | P2 | Small | None |
| K4 | Kernel | Replace the x86 stop-IPI change with sidecar handling (with O5) | P2 | Small, needs testing | None |
| K5 | Kernel | Size KHO scratch memory explicitly and test small VTL2 sizes | P0 | Small, plus testing | Prevents a ~100 ms regression |
| K6 | Kernel | Decide on the loader: `kexec_file_load` + ELF loader, or `kexec_load` | P0 (decision) | — | Depends on the choice |
| K7 | Kernel | Trim the ELF loader and split it for upstream | P1/P2 | Small–medium | None |
| K8 | Kernel | Drop unused commits and trim the selftests | P1 | Small | None |
| K9 | Kernel | Regenerate the HCL config with the product toolchain | P1 | Small | None |
| K10 | Kernel | Combine the per-CPU broadcasts in the parallel teardown | P2 | Small | Slightly less |
| K11 | Kernel | Bus-master clearing on kexec for kept-alive devices | P0 (validate) | Small if needed | None |
| K12 | Kernel | Update the OOT commit list | P1 | Small | None |
| O1 | OpenVMM | Remove the sidecar kexec cancel path | P1 | Small | None |
| O2 | OpenVMM | Turn on MANA keepalive for kexec | P1 | One line, plus testing | Lower network outage |
| O3 | OpenVMM | Validate NVMe and MANA keepalive with live devices | P0 | Testing | — |
| O4 | OpenVMM | Carry the measured config, SLIT and PPTT across kexec | P0 | Small (1–2 days) | None |
| O5 | OpenVMM | Sidecar ignores stray interrupt vectors (with K4) | P2 | Small | None |
| O6 | OpenVMM | Rebuild the command line and device tree with the new boot shim | P0 | Large (3–5 weeks) | Adds at most ~2.5 ms, likely much less |
| O7 | OpenVMM | Check the initrd CRC before VM stop (part of O6) | P0 | Small | Removes the CRC from the blackout |
| O8 | OpenVMM | Pass an explicit KHO scratch size on the command line (with K5) | P0 | Small | Prevents a ~100 ms regression |
| O9 | OpenVMM | Collect per-step boot-shim timings in host servicing | P1 | Measurement | — |
| O10 | OpenVMM | Drop commits that aren't part of the feature | P1 | Small | None |
| O11 | OpenVMM | Build boot parameters in OpenHCL, if K6 picks `kexec_load` | Conditional | Medium | Removes the checksum without KHO |
| V1 | Both | Ask the Hyper-V team to confirm the AP restart after kexec is supported | P0 | — | — |

---

## Kernel

### K1. Remove the sidecar kexec cancel ioctl (P1)

**What:**

- Remove `MSHV_VTL_SIDECAR_CANCEL_KEXEC` (`_IO(MSHV_IOCTL, 0xf5)`) and
  `sidecar_cancel_kexec()`.
- After that, prepare is one-way: once it succeeds, the VTL2 instance
  either kexecs or shuts down.

**Why:**

- Prepare runs only after OpenHCL has stopped the VM, saved state and shut
  down devices.
- After prepare, only two things can fail: the online-CPU check, and the
  kexec reboot syscall's early `-EBUSY`/`-EINVAL` check. Both make the
  worker exit, because nothing restarts the devices.
- So cancel can't help the old instance recover. It's UAPI we would have to
  maintain, and nothing exercises it.

**Where:**

- [`include/uapi/linux/mshv.h:489`](../../OHCL-Linux-Kernel/include/uapi/linux/mshv.h#L489)
- [`drivers/hv/mshv_vtl_sidecar.c:440`](../../OHCL-Linux-Kernel/drivers/hv/mshv_vtl_sidecar.c#L440),
  and the ioctl switch at line 465.
- Commit `61798c1c6ff2`.

**Pairs with:** O1. Removing it needs retesting.

### K2. Tear down stale VTL state in the old kernel (P1)

**Status:** done on kernel branch `user/hargar/kexec-2026-6.18-vtl-teardown`.
`1cb59869ad9e` is dropped (no cleanup in the next kernel, no boot loader
ID check), and `5eb6f8493f90` adds a CPU-offline callback and a reboot
notifier that, on every online CPU, disable the register page and mask
SINT0 and SINT7 before kexec. Pages are not freed: user space may still map
them. For testing only, `user/hargar/kexec-2026-6.18-vtl-teardown-debug`
adds a commit that reports, without changing anything, any state the
previous kernel left enabled.

**What:**

- Add the missing offline (teardown) callback to the `mshv_vtl` per-CPU
  online/offline state `"hyperv/vtl:online"`. It should:
  - disable the VTL register page,
  - mask the interception SINT (SINT0),
  - free the per-CPU register page and run page.
- Call this teardown on every online CPU during kexec. Either:
  - add it to the existing per-CPU pass in `hv_kexec_cpu_die()`, or
  - use a reboot notifier, as KVM guests do (`kvm_pv_reboot_notify`).
- Treat the new kernel's cleanup (`1cb59869ad9e`) as a safety net, or drop
  it. Dropping it also removes the kexec-boot detection (boot loader ID
  `0x0d`) and the early boot-CPU hypercall.

**Why:**

- **Correctness:**
  - The register page is a hypervisor **overlay page** on a page the old
    kernel allocated.
  - After the jump, the new kernel sees that memory as free. A lot runs
    before its cleanup: the segment copy, purgatory, the bootstrap, sidecar
    startup, and early Linux boot. Other CPUs aren't cleaned until the
    `mshv_vtl` driver initializes.
  - Anything placed in those pages before then can be corrupted.
    `1cb59869ad9e` already mentions scheduler crashes from this.
  - Only the old kernel can close the gap, because it's the only code that
    runs before the memory is reused.
- **Standard practice:**
  - `hv_machine_shutdown()` already does this for the VP-assist page, the
    SynIC pages, the synthetic timers, and the hypercall and TSC pages.
  - KVM guests turn off steal-time, PV EOI, async page fault and kvmclock
    before kexec.
  - The VTL register page is the one hypervisor-shared page that
    `mshv_vtl` never tears down.
- **Upstream reason:**
  - Upstream `mshv_vtl` (since v6.19) registers its per-CPU online/offline
    callbacks with no offline callback.
  - Every time a CPU comes online, it allocates a new run page and register
    page, and nothing frees them. So every offline/online cycle leaks pages
    and leaves the old register page set up.
- **Blackout:** no measurable change. It's a few register writes per CPU,
  in parallel.

**Where:**

- [`drivers/hv/mshv_vtl_main.c:1208`](../../OHCL-Linux-Kernel/drivers/hv/mshv_vtl_main.c#L1208),
  where the online/offline callbacks are registered with `NULL` teardown.
- [`drivers/hv/mshv_vtl_main.c:696`](../../OHCL-Linux-Kernel/drivers/hv/mshv_vtl_main.c#L696),
  where the register page is set up.
- [`arch/x86/hyperv/hv_init.c:274`](../../OHCL-Linux-Kernel/arch/x86/hyperv/hv_init.c#L274)
  (`hv_kexec_cpu_die`).
- [`arch/x86/kernel/cpu/mshyperv.c:196`](../../OHCL-Linux-Kernel/arch/x86/kernel/cpu/mshyperv.c#L196)
  (`hv_machine_shutdown`).
- Precedent: [`arch/x86/kernel/kvm.c:757`](../../OHCL-Linux-Kernel/arch/x86/kernel/kvm.c#L757).

**Also fix:**

- `1cb59869ad9e`'s commit message says secondary CPUs use "the existing
  `on_each_cpu()` path", but this commit is what adds that path.
- Its second cleanup runs on every boot, not just kexec boots. That's
  harmless on cold boot.

**Sidecar CPUs:**

- These aren't covered here, and don't need to be.
- Their pages are in the old sidecar's region, which the new sidecar never
  reuses.
- The new sidecar cleans their state when it starts (`66039f3a2`).

### K3. Split the sidecar ownership commit (P2)

**What:**

1. Split `61798c1c6ff2` into three commits:
   - checking sidecar ownership when the driver loads (this also tightens
     cold boot),
   - the prepare ioctl,
   - the x86 stop-IPI change (or replace it, see K4).
2. Unused sidecar nodes have a zeroed control page, and loading the driver
   for them returns `-EINVAL`. Return `-ENODEV` instead, so the driver core
   doesn't log a probe failure.

**Where:**
[`drivers/hv/mshv_vtl_sidecar.c:567`](../../OHCL-Linux-Kernel/drivers/hv/mshv_vtl_sidecar.c#L567)
(`sidecar_probe`).

### K4. Replace the x86 stop-IPI change (P2, needs testing)

**What:**

- Drop `x86_kexec_preserve_offline_cpus` and the change to
  `native_stop_other_cpus()`.
- Make the sidecar acknowledge and ignore interrupt vectors it doesn't use
  (see O5).

**Why:**

- On kexec, Linux sends the stop IPI (`REBOOT_VECTOR`, 0xf8) to all CPUs
  except itself, which includes sidecar CPUs.
- The sidecar's interrupt table only covers vectors up to 0x20, so the
  sidecar would fault on it.
- Fixing this in the sidecar removes a core x86 change we'd otherwise
  carry out of tree.
- CPUs that Linux took offline through hotplug are already woken
  separately on the kexec path.

**Where:**
[`arch/x86/kernel/smp.c:196`](../../OHCL-Linux-Kernel/arch/x86/kernel/smp.c#L196).

### K5. Size KHO scratch memory explicitly and test small VTL2 sizes (P0)

**What:**

- Pass an explicit scratch size on the command line, rather than the
  default (200% of early kernel reservations, globally and per NUMA node).
  See O8.
- Test kexec at the smallest VTL2 size we support (the 70 MiB default
  manifest).

**Why:**

- **Memory cost:**
  - With `kho=on`, reserved memory on a 1 GiB VTL2 goes from about 48 MiB
    to about 238 MiB.
  - After boot, that memory is released as CMA, so only movable pages (user
    memory, page cache) can use it.
  - The reservation happens on every boot, including cold boot.
- **Silent failure:**
  - If the scratch area can't be reserved, KHO turns itself off.
  - The old kernel then doesn't skip the purgatory checksum, and kexec
    silently costs about 100 ms more.
- **Upstream rename:** upstream renamed `kho_scratch=` to `kho_bootmem=`,
  so the option has to match the kernel version.

**Alternatives:** CMA (`cma=64M`, about 3 ms faster `kexec_jump` in
earlier tests), or `kexec_load`, which has no checksum at all (K6).

### K6. Decide on the kexec loader (P0 decision)

**Option A: keep `kexec_file_load` and the ELF loader.**

- We have to upstream or carry the ELF loader (`8ad56701ea01`).
- We need KHO or CMA to skip the checksum.
- **Upstream risk:** jumping straight into an uncompressed `vmlinux` isn't
  covered by the documented x86 boot protocol. The documented 64-bit entry
  point is the compressed kernel's.
- **Cost:** no KASLR, and loading is refused when LA57 or 32-bit EFI
  runtime services are active.

**Option B: switch to `kexec_load` (`CONFIG_KEXEC`).**

- **Pros:**
  - Upstream already supports it, so there's no loader to upstream.
  - It runs no purgatory, so there's no checksum and no need for KHO or CMA
    (and none of K5's memory cost).
- **Cons:**
  - OpenHCL has to build the boot parameters, e820 map and device-tree
    setup data itself (O11).
  - The bootstrap takes over purgatory's register setup.
  - There's no in-kernel signature check.
  - It's blocked under kernel lockdown. Our config doesn't enable lockdown
    today.

**Decide this first:** it determines whether K5, K7, the KHO commits and
the selftests are needed at all.

### K7. Trim the ELF loader and split it for upstream (P1/P2)

**What:**

1. **Signatures:**
   - Our tree: drop appended-signature support. `CONFIG_KEXEC_SIG` is
     disabled, and our composite image is built at runtime, so there's no
     pre-signed image to check.
   - Upstream: maintainers may ask for signature support.
2. Remove the crash-kexec code paths once crash dump is disabled in the
   config (K9).
3. For upstream, post it as a series:
   - a patch that moves the shared boot-parameter setup out of the bzImage
     loader,
   - the ELF loader,
   - the selftests and documentation.
4. Document how the kernel expects to be entered (`vmlinux` 64-bit entry,
   RSI = boot parameters), or explain why that's acceptable.

**Where:** `8ad56701ea01`
(`arch/x86/kernel/kexec-elf64.c`, `arch/x86/kernel/kexec-file.c`).

### K8. Drop unused commits and trim the selftests (P1)

- **Drop `180264028f9c`** (in-kernel digest check):
  - It's disabled in the config and replaced by the upstream checksum skip.
  - It still changes purgatory and core kexec code.
- **Drop `8af1c8b71013`** (DMA CMA config): only needed if CMA is chosen
  over KHO (K5).
- **Trim `8c8ec2981586`** (selftests): it changes existing upstream test
  scripts and `MAINTAINERS`, which makes every rebase harder. Keep only the
  new test, or hold it for the upstream series.

### K9. Regenerate the HCL config (P1)

**What:** regenerate `17f9d0b08c95` with the product toolchain, and set
`# CONFIG_CRASH_DUMP is not set` (which also turns off `PROC_VMCORE`).

**Why:**

- It was generated with GCC 11.4 and downgrades the product's recorded
  toolchain from GCC 13.3, along with the binutils, Rust and pahole
  versions.
- It also turns on crash dump and `/proc/vmcore`, which we don't use.

### K10. Combine the per-CPU broadcasts in the parallel teardown (P2)

**What:**

- `dae4b5b375a0` sends three separate IPI broadcasts: timers, SynIC and
  per-CPU Hyper-V state.
- Combine them into one pass where the ordering allows it.

**Why:** a small further saving on `kexec_jump`. The commit is also a good
candidate to upstream on its own; see the upstream plan.

### K11. Bus-master clearing on kexec for kept-alive devices (P0, validate)

**What:**

- During kexec, the old kernel's `device_shutdown()` clears bus mastering
  on every PCI device in D0–D3hot, which stops their DMA.
- Host servicing never runs this.
- The new instance turns bus mastering back on when it reopens a VFIO
  device. Until then, a kept-alive NVMe or MANA device with I/O in flight
  can't complete DMA.

**Action:**

- Test this as part of O3.
- If it causes problems, skip clearing bus mastering during kexec for
  devices that VFIO keeps alive.

**Where:**

- [`drivers/pci/pci-driver.c:512`](../../OHCL-Linux-Kernel/drivers/pci/pci-driver.c#L512)
  (`pci_device_shutdown`).
- [`vm/devices/user_driver/src/vfio.rs:205`](../vm/devices/user_driver/src/vfio.rs#L205)
  (`enable_device`).

### K12. Update the OOT commit list (P1)

**What:** add every kexec commit that stays out of tree to
`MSFT-Merge/commit-log`.

**Why:**

- None of the kexec commits are listed today. The last update was
  `b17a96291e0f`, before the kexec work.
- Expected to stay out of tree: the sidecar ownership changes (the sidecar
  driver itself is out of tree), and any loader or KHO pieces that aren't
  upstream yet.

---

## OpenVMM

### O1. Remove the sidecar kexec cancel path (P1)

**What:**

- Remove the cancel wrappers and the call in `kexec_after_servicing`.
- On failure after prepare, the worker exits, as it does today.

**Where:**

- [`openhcl/hcl/src/ioctl.rs:1996`](../openhcl/hcl/src/ioctl.rs#L1996)
- [`openhcl/sidecar_client/src/lib.rs:64`](../openhcl/sidecar_client/src/lib.rs#L64)
  and line 201.
- [`openhcl/virt_mshv_vtl/src/lib.rs:887`](../openhcl/virt_mshv_vtl/src/lib.rs#L887)
- [`openhcl/underhill_core/src/dispatch/mod.rs:828`](../openhcl/underhill_core/src/dispatch/mod.rs#L828)
- Commit `68af7fe38`.

**Pairs with:** K1.

### O2. Turn on MANA keepalive for kexec (P1)

**What:** when building the kexec request's flags, add
`.with_enable_mana_keepalive(self.mana_keep_alive.is_enabled())`. This is
the same change `880c0e681` made for NVMe.

**Why:**

- MANA keepalive is opt-in and off by default in both paths. It needs:
  - `OPENHCL_MANA_KEEP_ALIVE=host,privatepool` in OpenHCL's config, and
  - the host's `enable_mana_keepalive` flag (host servicing only).
- The kexec path passes only the NVMe flag. So even when MANA keepalive is
  configured, the shared servicing code turns it off, and MANA is always
  reset and re-initialized across kexec.

**Where:**
[`openhcl/underhill_core/src/dispatch/mod.rs:742`](../openhcl/underhill_core/src/dispatch/mod.rs#L742).

**Depends on:** O3 and K11.

### O3. Validate NVMe and MANA keepalive with live devices (P0)

**What:** run kexec with NVMe (and later MANA) devices attached and I/O in
flight. Confirm the controllers are kept alive, the queues survive, and
data is intact.

**Why:**

- The captured kexec runs restored 0 NVMe devices.
- Kexec also clears bus mastering, which host servicing doesn't (K11).

### O4. Carry the measured config, SLIT and PPTT across kexec (P0, small)

**What:** before the jump, write the following into the config region the
next instance reads:

- the **new** IGVM's measured config page, which staging already extracts
  to find the kexec descriptor, and
- the old instance's SLIT and PPTT tables, which are host-provided and
  haven't changed.

**Why:**

- The old instance zeroes the config region after reading it.
- So after kexec, OpenHCL falls back to defaults, and the product policy is
  lost.
- In host servicing, the host reloads these pages from the new IGVM.

**Where:**

- [`openhcl/underhill_core/src/dispatch/kexec_prepare.rs:494`](../openhcl/underhill_core/src/dispatch/kexec_prepare.rs#L494)
  (`extract_payload`).
- `openhcl/underhill_core/src/loader/vtl2_config/mod.rs`, around lines
  633 and 765: the config region mapping and the zeroed-config fallback.

**Effort:** about 1–2 days.

### O5. Sidecar ignores stray interrupt vectors (P2, with K4)

**What:** extend the sidecar's interrupt table to cover all 256 vectors,
with a handler that acknowledges and ignores unexpected ones. This lets the
kernel drop its stop-IPI change (K4).

**Where:**
[`openhcl/sidecar/src/arch/x86_64/init.rs:95`](../openhcl/sidecar/src/arch/x86_64/init.rs#L95)
(`IRQ` is 0x20, and the interrupt table ends there).

### O6. Rebuild the command line and device tree with the new boot shim (P0, large)

**Why:**

- Kexec reuses the running instance's command line (`/proc/cmdline`) and
  device tree (`/sys/firmware/fdt`).
- Host servicing runs the new boot shim, which rebuilds both from the new
  IGVM.
- Once host servicing is removed, a release that changes any of the
  following won't take effect until a cold boot:
  - the kernel parameters the boot shim generates,
  - the IGVM's static command line,
  - the device-tree format.
- Example: `kho=on` can only be introduced by a cold boot or host
  servicing.

**What:**

1. **Save the boot-shim inputs at every boot:**
   - The boot shim writes the inputs it builds the command line and device
     tree from: partition info, boot options, host command line, VMBus
     connection ID, keepalive capabilities and console settings.
   - It writes them to reserved memory, next to the memory topology it
     already persists.
   - The format is a versioned protobuf, so a newer boot shim can read an
     older one's record.
2. **Share the build code:** split the boot shim's command-line and
   device-tree code so it can build from either the host device tree or the
   saved inputs.
3. **Pass the new image's data to the bootstrap:** at staging, OpenHCL adds
   the new IGVM's static command line and measured config to the composite
   metadata.
4. **Rebuild in the bootstrap:** the bootstrap, which is the new
   `openhcl_boot`, builds a fresh command line and device tree with the new
   code. This replaces patching the carried device tree and the padded
   `boot_cpus=` placeholder.
5. **Mostly supersedes O4,** since the measured config arrives through the
   composite metadata.

**Bootstrapping:** the first kexec only works after one cold boot with the
updated boot shim, because older boot shims don't save these inputs.

**Effort:** about 3–5 weeks for one engineer, including version-pair
testing. Rough estimate.

**Blackout:**

- **Upper limit:** about 2.5 ms, the full boot shim's non-sidecar work in
  host servicing.
- **Avoided:** parsing the host device tree, by reading the saved inputs
  instead.
- **Moved before VM stop:** the initrd CRC (O7).
- **Remaining:** building the command line and device tree, which is
  computation on small data and likely well under 1 ms. To be measured
  (O9).
- **Near-zero alternative:** ship the build code in the new IGVM as a small
  helper program that the old OpenHCL runs during staging. This adds
  packaging work, so start with the bootstrap approach.

**Where:**

- [`openhcl/openhcl_boot/src/main.rs:90`](../openhcl/openhcl_boot/src/main.rs#L90)
  (`build_kernel_command_line`).
- `openhcl/openhcl_boot/src/dt.rs` (`write_dt`).
- [`openhcl/openhcl_boot/src/kexec.rs:512`](../openhcl/openhcl_boot/src/kexec.rs#L512)
  (`prepare_sidecar`).
- [`openhcl/underhill_core/src/dispatch/kexec_prepare.rs:200`](../openhcl/underhill_core/src/dispatch/kexec_prepare.rs#L200)
  (`build_kexec_cmdline`).

### O7. Check the initrd CRC before VM stop (P0, part of O6)

**What:**

- If the bootstrap rebuilds the boot environment, don't run the boot
  shim's software initrd CRC32 during blackout.
- Check the staged initrd bytes while the VM is still running instead.

**Note:** with KHO, nothing checks the segments after they're copied into
place. That's the same as today.

**Where:**
[`openhcl/openhcl_boot/src/main.rs:826`](../openhcl/openhcl_boot/src/main.rs#L826).

### O8. Pass an explicit KHO scratch size on the command line (P0, with K5)

**What:**

- Next to `kho=on`, add an explicit scratch size sized for the smallest
  VTL2 we support.
- Use `kho_scratch=` on 6.18, or `kho_bootmem=` on newer kernels.
- Only needed if K6 keeps `kexec_file_load` with KHO.

**Where:**
[`openhcl/openhcl_boot/src/main.rs:256`](../openhcl/openhcl_boot/src/main.rs#L256).

### O9. Collect per-step boot-shim timings in host servicing (P1)

**What:**

- Commit `85540a992` already logs a `shim steps:` line, with `dt`,
  `setup`, `sidecar`, `cmdline`, `initrd_crc` and `boot_params`.
- Run it on host servicing and fill in the results table in
  `kexec/comparison/vtl2-restart-window.md`.

**Why:** to see how the ~2.5 ms splits between steps, which sizes O6's
blackout cost.

### O10. Drop commits that aren't part of the feature (P1)

| Commit | Reason |
|---|---|
| `d47a14562`, `90b0891c9` | Cancel each other out (CMA added, then removed) |
| `897ee2a27` | Opt-in zstd initrd compression, unrelated to the feature |
| `5a3abec43` | Development guidance |
| `20bcbc74b`, `3a92ed1e6` | Investigation notes and logs |
| `f5e4f4a1a`, `85540a992` | Instrumentation only (optional; keep while measuring) |
| `db4e9e765` | Undoes the default VTL2 memory increase in `50e6c6261`, so the 70 MiB default is unchanged; squash it into `50e6c6261` |

### O11. Build boot parameters in OpenHCL (only if K6 picks `kexec_load`)

**What:**

- Load the composite with `kexec_load` instead of `kexec_file_load`.
- OpenHCL builds the boot parameters, e820 map, command line and
  device-tree setup data itself.
- The bootstrap sets up its own registers, which purgatory does today.
- Drop `kho=on` (no purgatory, so no checksum) and `KEXEC_FILE_FORCE_DTB`.

**Where:**
[`openhcl/underhill_core/src/dispatch/kexec_prepare.rs:109`](../openhcl/underhill_core/src/dispatch/kexec_prepare.rs#L109)
(`prepare_kexec`), and `openhcl/kexec_sys`.

---

## Open question for the Hyper-V team

### V1. AP restart after kexec (P0)

After kexec, both Linux and the new sidecar start CPUs that are still
halted in the old kernel or the old sidecar, using
`HvCallEnableVpVtl` and `HvCallStartVirtualProcessor`. This works in every
test, but nobody has confirmed it's supported behavior rather than an
accident. Ask the Hyper-V team to confirm.

---

## Upstream plan (kernel)

| Order | Step | Changes |
|---|---|---|
| 1 | Decide the loader approach | K6; post an RFC if we keep the ELF loader |
| 2 | Drop what's already upstream when rebasing onto 7.3+ | Checksum skip (`e9ec474b727c` = upstream `94f9cef0f51c`, v7.3). KHO empty-scratch fix (`2bcb091e5c25`): linux-next docs describe the same behavior, but confirm the upstream commit first. |
| 3 | Send the Hyper-V fixes to linux-hyperv | a. Parallel teardown (`dae4b5b375a0`, with K10). b. `mshv_vtl` per-CPU teardown (K2), after 3a if it uses the same pass. |
| 4 | Upstream the ELF loader series, if K6 keeps it | K7 and the trimmed selftests (K8) |
| 5 | Keep the rest out of tree and make it smaller | K1, K3, K4/O5, K9, K12 |

**Why this order:**

- The decision on the slowest, riskiest item comes first, because it
  decides whether KHO and the ELF loader matter at all.
- The Hyper-V fixes don't depend on that decision and help upstream on
  their own, so they can go out right away.
- Sidecar can't go upstream until the sidecar driver itself does.
