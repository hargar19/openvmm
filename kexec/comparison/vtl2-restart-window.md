## Why the VTL2 Restart Window Is Shorter with Kexec

Logs compared:
- Kexec: `kexec_jump_time-comparison/withParallelTeardown/Run1`
- Host servicing: `sidecar-work/sidecar-enable-servicing/sidcar-enable-servicing-logs.md`

The restart window runs from the end of the log flush to the jump into the
new Linux kernel. Host servicing takes **20.3 ms** for it (`handoff` 16.9 +
`bootloader` 3.4). Kexec takes **6.0 ms** (`kexec_prep` 0.17 + `kexec_jump`
4.85 + `bootstrap` 0.94), or about 10.5 ms before parallel teardown.

### Side-by-side flow

The boot shim and the bootloader are the same component, `openhcl_boot`,
measured as the `bootloader` phase. Host servicing runs it after the host
resets VTL2. Kexec doesn't reset VTL2 and doesn't run `openhcl_boot`. It
runs the composite bootstrap instead, a small build from the same crate.

The host-side steps come from OpenVMM's `complete_reload_igvm()`. The
Hyper-V host's steps aren't visible, but it has to do the same work.

| # | Stage | Host servicing | Kexec | Phase (host / kexec) |
|---|---|---|---|---|
| 0 | Prepare the new image (before VM stop, no blackout) | Host reads and parses the new IGVM file | OpenHCL extracts the kernel, initrd, sidecar and bootstrap from the IGVM, builds the composite ELF, and calls `kexec_file_load`. The kernel loads the segments into staging memory (directly to their final address with `cma=64M`). | outside blackout |
| 1 | Stop, save, shut down devices, flush logs | Same code | Same code | `stop` … `flush` |
| 2 | Hand over the saved state | Encode about 118 KiB; send it as 15 GET messages of 8 KiB each; wait for the host's ack. The old OpenHCL then idles. | Encode; copy into the persisted region; write the sidecar record; prepare the sidecar; check the online-CPU mask; write the trigger time; call `kexec_reboot` | `handoff` / `kexec_prep` |
| 3 | Stop the old VTL2 | The host stops all VPs from outside. The old Linux is dropped without running any shutdown code. | The old Linux shuts itself down: reboot notifiers, `device_shutdown()`, move to the boot CPU, `syscore_shutdown()` | `handoff` / `kexec_jump` |
| 4 | VMBus | The host force-resets the VTL2 VMBus server, closing every VTL2 channel | `hv_kexec_handler`: stimer cleanup; `vmbus_initiate_unload` sends UNLOAD and waits for the host to close the channels and reply; per-CPU SynIC cleanup | `handoff` / `kexec_jump` |
| 5 | Tear down CPU state | The host scrubs VTL2 state on every VP | VP-assist teardown on every CPU (in parallel); stop the other CPUs; disable the hypercall page | `handoff` / `kexec_jump` |
| 6 | Put the new image in place | The host writes every VTL2 page of the IGVM (kernel, initrd, boot shim, sidecar, bootstrap, page tables). It also builds the parameter pages: host device tree, MADT/SRAT/SLIT, command line, entropy. | `relocate_kernel` copies the 24.3 MiB of staged segments to their final addresses on one CPU (no copy with `cma=64M`). Purgatory skips its hash. | `handoff` / `kexec_jump` |
| 7 | Start VTL2 | The host sets VTL2 start registers on all VPs and resumes them. The BSP enters the boot shim. | The BSP jumps from purgatory to the bootstrap. The other CPUs stay halted from step 5. | `handoff` / `kexec_jump` |
| 8 | Read the configuration | The shim sets up hypercalls and parses the static command line. It reads the host device tree, then the persisted header and topology. It sets up logging and validates VP IDs. Memory setup, VP setup and the region hash are skipped on non-isolated x64. | The bootstrap checks the composite layout and reads and clears the sidecar record. Everything else is reused from the old kernel. | `bootloader` / `bootstrap` |
| 9 | Memory layout | The shim rebuilds it from the persisted topology and builds the e820 map and device tree for the kernel. | Reused: kexec passes the old kernel's e820 map and device tree unchanged (`KEXEC_FILE_FORCE_DTB`). | `bootloader` / — |
| 10 | Start the sidecar | The shim starts the sidecar on the APs | The bootstrap copies the new sidecar into its reserved region and starts it on the APs | `bootloader` / `bootstrap` |
| 11 | Command line | The shim builds the full command line | The bootstrap patches `boot_cpus` and the device tree `reg` in place | `bootloader` / `bootstrap` |
| 12 | Check the initrd | The shim runs a software CRC32 over the 8.1 MiB initrd | None | `bootloader` / — |
| 13 | Jump to Linux | The shim builds the boot params and takes its end timestamp. It then writes the device tree and jumps. | The bootstrap writes its timestamps into the command line and jumps | `kernel_init` starts |
| 14 | Linux boot through worker entry | Same: kernel boot, initrd unpack, init, `openvmm_hcl` | Same | `kernel_init` |
| 15 | Get the saved state back | Fetch from the host over GET | Parse the boot device tree, read the persisted region, decode | `state_read` |
| 16 | Rebuild the VM, restore, start | Same code; parses the boot device tree in `vm_config`; reports the restore result to the host | Same code; reuses the parsed device tree; no host report | `vm_*` … `start` |

- **`handoff` is fixed cost.** It took 16.5–17.3 ms in all eight host logs
  (one outlier at 21.2 ms), whether VTL2 Linux had 2 or 64 CPUs. So the
  host's restart doesn't depend on how many CPUs Linux has online.
- **Most of `handoff` is the host.** The state fetch in the other
  direction (`state_read`) takes 0.47 ms, so sending the state is probably
  about 0.5 ms. That leaves about 16 ms for the host's restart.
- **Most of `bootloader` is likely the initrd CRC.** For non-isolated x64,
  `setup_vtl2_memory`, `setup_vtl2_vp` and the imported-region hash all
  return early. The shim's CRC32 runs in software (the shim target has no
  SSE). It takes 3.4 ms for 8.1 MiB on a 2.3 GHz Xeon E5 v4, so it is
  probably most of the ~2.5 ms of non-sidecar shim time on the test host.
  Kexec skips it.

### Who runs what

"Host" means the Hyper-V root partition: the Windows host OS (build
10.0.29667 in these runs) and the VM worker process (`vmwp.exe`) that
manages this VM, including its VMBus server and guest emulation device.
"Hypervisor" means the Microsoft hypervisor underneath it. Hyper-V is both
together. The host steps listed here come from OpenVMM's
`complete_reload_igvm()`, which plays the same role as `vmwp`. Hyper-V's
own code isn't visible, so its exact steps and order may differ.

There is no separate bootloader. "Boot shim", "bootloader" and
`openhcl_boot` are the same program, timed as the `bootloader` phase. After
a host reset, the VTL2 boot CPU starts in it directly. On a VTL2-only
reload, the host skips all VTL0 pages and VTL0 registers. VTL0 memory and
VTL0 firmware are untouched in both paths.

#### Host servicing: VTL2 reset

| Order | What runs | Who runs it, where | Who starts it |
|---|---|---|---|
| 1 | Stop all VPs | Host worker process | Host, after the saved-state ack |
| 2 | Reset the VTL2 VMBus server and close every VTL2 channel | Host | Host |
| 3 | Reload the IGVM for VTL2: write every VTL2 page, the VTL2 VP context and the parameter pages (device tree, MADT/SRAT/SLIT, command line, entropy) | Host | Host |
| 4 | Scrub VTL2 state on every VP, set the VTL2 start registers | Host, through the hypervisor | Host |
| 5 | Resume the VPs | Hypervisor | Host |
| 6 | Boot shim `openhcl_boot` | VTL2 boot CPU, no OS | Hypervisor, at the IGVM VP-context entry |
| 7 | Sidecar kernel | VTL2 APs in sidecar nodes | Boot shim calls the sidecar entry, which starts each AP with `HvCallEnableVpVtl` and `HvCallStartVirtualProcessor` |
| 8 | VTL2 Linux kernel | Boot CPU, then the `boot_cpus` APs | Boot shim jumps to it. Linux starts its APs with the same two hypercalls. |
| 9 | `underhill_init`, then `openvmm_hcl` | VTL2 userspace | Linux kernel, then `underhill_init` |

#### Kexec

| Order | What runs | Who runs it, where | Who starts it |
|---|---|---|---|
| 1 | `kexec_reboot` | Old `openvmm_hcl` | Old OpenHCL, after saving to the persisted region |
| 2 | Shutdown: reboot notifiers, `device_shutdown()`, VMBus UNLOAD, stimer/SynIC/VP-assist teardown on each CPU, stop the other CPUs, disable the hypercall page | Old VTL2 Linux kernel | Old kernel |
| 3 | `relocate_kernel`: copy the staged segments to their final addresses | Old kernel's relocation code, boot CPU | Old kernel |
| 4 | Purgatory (hash skipped) | Boot CPU, no OS | Relocation code |
| 5 | Composite bootstrap (small build of `openhcl_boot`) | VTL2 boot CPU, no OS | Purgatory jumps to the composite ELF entry |
| 6 | Sidecar kernel | VTL2 APs in sidecar nodes | Bootstrap calls the same sidecar entry, with the same hypercalls |
| 7 | VTL2 Linux kernel | Boot CPU, then the `boot_cpus` APs | Bootstrap jumps to it. Linux starts its APs with the same hypercalls. |
| 8 | `underhill_init`, then `openvmm_hcl` | VTL2 userspace | Linux kernel, then `underhill_init` |

The host's only part in kexec is answering the VMBus UNLOAD by closing
the VTL2 channels. The hypervisor serves the hypercalls.

#### Same or different

| Stage | Host servicing | Kexec | Same? |
|---|---|---|---|
| Stop the old VTL2 | The host stops the VPs. The old Linux is dropped without running any shutdown code. | The old Linux shuts itself down | **Different** |
| VMBus | The host force-resets the server | Linux sends UNLOAD; the host closes the channels | **Different trigger, same result** |
| CPU state | The host scrubs VTL2 state on every VP | The old kernel tears down per-CPU Hyper-V state and halts the APs | **Different** |
| New image in memory | The host writes the IGVM pages during blackout | Staged before VM stop; copied in-guest (no copy with `cma=64M`) | **Different** |
| First code in the new VTL2 | Boot shim, started by the host | Purgatory, then the bootstrap, started by the old kernel | **Different** |
| Memory layout, e820, device tree | Built by the boot shim | Reused from the old kernel; the bootstrap patches `boot_cpus` and the sidecar `reg` | **Different** |
| Initrd check | Boot shim CRC32 | None | **Different** |
| Sidecar kernel | Started by the boot shim | Started by the bootstrap | **Same binary and hypercalls; different launcher** |
| AP startup | APs come out of the host's reset | APs were halted by the old kernel. Starting them again works in practice, but the reason isn't confirmed. | **Same hypercalls; different starting state** |
| Linux kernel and initrd | Same image | Same image | **Same** |
| Userspace and VM restore | Saved state fetched from the host | Saved state read from persisted memory | **Same code; different state source** |
| VTL0 | Untouched | Untouched | **Same** |

Every **Different** row falls in the restart window (steps 2–12), which is
where kexec saves its 14.37 ms. From the Linux kernel onward, both paths
run the same code.

### Timings per step

Times are in ms. Delta is kexec minus host, so a negative delta means kexec
is faster. Where a phase covers several steps, its time is on the subtotal
row.

These two logs aren't from matched setups. The host log used host build
29627, about 256 MiB of VTL2, the Oct 5 kernel and `HVLITE_LOG=info`. The
kexec run used 29667, 1 GiB, the Nov 3 kernel with parallel teardown, and
debug logging. So the "Cause" column separates what kexec saves from what
differs between the setups.

| # | Stage | Host servicing | Host | Kexec | Kexec | Delta | Cause |
|---|---|---|---|---|---|---|---|
| 1 | Stop, save, shut down devices, flush logs | `stop`+`save`+`shutdown`+`flush` | 3.73 | same | 4.07 | +0.34 | Same code; noise |
| 2 | Hand over the saved state | in `handoff` | — | `kexec_prep` | 0.17 | — | |
| 3–7 | Stop old VTL2, VMBus, CPU teardown, put image in place, start VTL2 | in `handoff` | — | `kexec_jump` | 4.85 | — | |
| **2–7** | **VTL2 reset** | `handoff` | **16.90** | `kexec_prep`+`kexec_jump` | **5.02** | **−11.88** | **Kexec**: no host reload of VTL2; image staged before VM stop |
| 8, 9, 11, 12 | Config, memory layout, command line, initrd CRC | `bootloader` minus sidecar | 2.52 | in `bootstrap` | — | — | |
| 10 | Start the sidecar | `sidecar_elapsed` | 0.91 | in `bootstrap` | — | — | |
| **8–12** | **Code before Linux** | `bootloader` | **3.43** | `bootstrap` | **0.94** | **−2.49** | **Kexec**: no boot shim, memory layout reused, no initrd CRC |
| **2–12** | **Restart window** | | **20.33** | | **5.96** | **−14.37** | **Kexec** |
| 13–14 | Early kernel boot, up to initramfs unpack | | 14.64 | | 18.39 | +3.75 | Setup: likely 1 GiB vs 256 MiB of VTL2 to initialize |
| 13–14 | Unpack the initrd | | 112.56 | | 111.31 | −1.25 | Same work |
| 13–14 | Free init memory | | 1.37 | | 1.36 | −0.01 | Same work |
| 13–14 | `sysctl` RCU wait | | 47.41 | | 37.35 | −10.07 | Timer-tick rounding (HZ=100); random per boot |
| 13–14 | Kernel entry before timestamp 0, plus init through worker entry (host also includes the shim's device tree write) | | 15.36 | | 15.91 | +0.55 | Same work |
| **13–14** | **Linux boot** | `kernel_init` | **191.35** | `kernel_init` | **184.31** | **−7.04** | Mostly the RCU tick |
| 15 | Read device platform settings | `settings` | 0.24 | `settings` | 0.44 | +0.20 | Noise |
| 15 | Get the saved state back | `state_read`: GET fetch and decode | 0.47 | `state_read`: device tree parse 1.96, read 0.08, decode 0.08 | 2.19 | +1.73 | Kexec parses the device tree here; the host path does it in `vm_build` |
| 15 | Compatibility fixups | `state_fixup` | 0.10 | `state_fixup` | 0.09 | −0.01 | Same code |
| 16 | Rebuild the VM | `vm_build` (includes the device tree parse) | 12.11 | sum of `vm_*` | 6.64 | −5.47 | Different OpenVMM builds |
| 16 | Restore state units | `restore` | 26.69 | `restore` | 29.19 | +2.50 | Likely `state_unit=debug` logging |
| 16 | Notify host, wait to resume | `restore_notify`+`resume_wait` | 0.04 | same | 0.09 | +0.04 | Noise |
| 16 | Start state units | `start` | 0.56 | `start` | 4.08 | +3.52 | Likely `state_unit=debug` logging |
| | **Total blackout** | | **255.61** | | **237.04** | **−18.57** | |

- **Kexec saves 14.37 ms, all in the restart window:** 11.88 ms in the
  VTL2 reset and 2.49 ms in the code before Linux. Every other row runs the
  same code in both paths.
- **The other −4.2 ms comes from the different setups:**
  - −10.07 ms from a luckier RCU tick
  - −3.74 ms from different OpenVMM builds (`state_read` plus `vm_build`)
  - +6.02 ms from debug logging (`restore` plus `start`)
  - +3.75 ms from early kernel boot of the larger VTL2
- **The two subtotals can't be broken down further yet.** The host's
  16.90 ms `handoff` stays one number until the instrumentation splits it
  into `state_send` and `host_restart`. Kexec's 4.85 ms `kexec_jump` has no
  sub-step times, because the old kernel's logs are lost at the jump.
- **How the kernel boot was split:** from kmsg timestamps. The kernel's
  timestamp 0 through "Unpacking initramfs", then through "Freeing initrd
  memory", through the last "Freeing unused kernel image", and through
  "Run /underhill-init". The last row is `kernel_init` minus those four
  pieces.

### Instrumentation (commit `85540a992`, INSTRUMENTATION only)

- **`handoff` split.** Right after the host acks the saved state, the
  outgoing instance writes the time into the persisted servicing region.
  The incoming instance then reports `state_send` (flush to ack) and
  `host_restart` (ack to shim start) instead of `handoff`.
- **`shim steps:` log line.** `openhcl_boot` logs how long each of its steps
  takes: `dt`, `setup`, `sidecar`, `cmdline`, `initrd_crc` and
  `boot_params`. After a kexec, the line in the log comes from the cold
  boot's shim, because the bootstrap doesn't run `openhcl_boot`.

### Test procedure

The outgoing image must contain the instrumentation. So cold boot with the
new IGVM, then service to the same IGVM.

1. **Matched host-servicing runs.** Host 29667, 1 GiB VTL2, 64 VPs, sidecar
   `boot_cpus=0,32`, the same kernel and IGVM as the kexec runs, and
   `HVLITE_LOG=info,underhill_core::worker=debug,state_unit=debug`. Do 5 or
   more runs, each servicing once after its own cold boot.
2. **Attribution under host servicing.** Change one thing at a time and
   watch `host_restart`:
   - VTL2 RAM 256 MiB vs 1 GiB: does the host touch all of VTL2 memory?
   - 8 vs 64 VPs: is there a per-VP reset cost?
   - initrd gzip vs `--initrd-zstd` (a smaller IGVM): what does writing the
     IGVM pages cost?
3. Optional: a WPR trace of `vmwp` on the host during servicing.

Collect these lines from each run:
- `servicing blackout phases`
- `openhcl_boot log line="[INFO] shim steps: ..."`

### Results

| Setup | `state_send` | `host_restart` | `bootloader` | `initrd_crc` |
|---|---|---|---|---|
| 1 GiB, 64 VPs, gzip | | | | |
| 256 MiB, 64 VPs, gzip | | | | |
| 1 GiB, 8 VPs, gzip | | | | |
| 1 GiB, 64 VPs, zstd | | | | |
