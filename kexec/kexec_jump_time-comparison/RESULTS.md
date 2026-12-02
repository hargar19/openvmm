## Parallel Hyper-V Teardown on Kexec: A/B Results

Kernel commit under test: `dae4b5b375a0` ("x86/hyperv: tear down per-CPU
Hyper-V state in parallel on kexec") on `user/hargar/kexec-2026-6.18`.

### Setup

| | `withoutParallelTeardown` | `withParallelTeardown` |
|---|---|---|
| Kernel | `e9ec474b727c` (built 2026-11-03 23:16) | `dae4b5b375a0` (built 2026-11-03 23:10) |
| Runs | 10 | 11 |

Everything else is identical: OpenVMM `db4e9e765`, host build 10.0.29667,
1 GiB VTL2, 64 VPs with sidecar (`boot_cpus=0,32`), `kho=on`, and
`HVLITE_LOG=info,underhill_core::worker=debug,state_unit=debug`. Each run is
one kexec after its own cold boot.

### Results

Medians, with the range in brackets:

| Metric | Without | With | Difference |
|---|---|---|---|
| `kexec_jump` | 9.34 ms (9.25–9.80) | 4.98 ms (4.85–5.31) | **-4.36 ms** (p=0.0004) |
| Blackout `total` | 251.4 ms (240.0–252.4) | 237.6 ms (233.8–247.8) | -13.8 ms (mostly noise, see below) |
| `total` minus the `sysctl` RCU wait | 205.2 ms (202.8–207.3) | 200.2 ms (197.4–201.4) | **-5.0 ms** (p=0.001) |
| `total` minus RCU wait and `kexec_jump` | 195.8 ms | 195.2 ms | -0.6 ms (unchanged) |

- **`kexec_jump`:** the ranges don't overlap; every run with the patch is
  faster than every run without it. Run-to-run spread is about 0.1-0.2 ms.
- **Blackout:** the patch saves about 5 ms, or 2% of the blackout. The raw
  difference in totals (-13.8 ms) is mostly noise: the `sysctl` RCU wait
  takes either ~36 ms or ~46 ms per boot, and the "with" set happened to get
  the short wait more often (7 of 11 runs vs 3 of 10). Within each RCU group
  the difference is -3.6 ms (~36 ms group) and -4.8 ms (~46 ms group).
- **The RCU wait is unrelated to the patch.** The wait happens in the
  incoming kernel's boot, which never runs the patched shutdown code. With
  `CONFIG_HZ=100` it is rounded to 10 ms timer ticks, so it lands on ~36 or
  ~46 ms depending on tick alignment. Cold boots and host servicing, where no
  outgoing kernel shuts down at all, show the same two values. The 3/10 vs
  7/11 split is not significant (Fisher exact test, p=0.20).
- **No other phase changed:** `stop`, `save`, `kexec_prep`, `bootstrap`,
  `restore`, `vm_finish`, `start` and initrd unpack (112 ms) are the same
  within noise.
- **No new warnings:** neither set logs a kernel warning; the
  `WARN_ON_ONCE` in the new SynIC cleanup never fired.

### Conclusion

Keep the commit. It saves a consistent ~4.4 ms of `kexec_jump` and ~5 ms of
blackout at 64 VPs, with no side effects. The serial teardown cost grows with
the number of Linux-owned CPUs, so the saving should be larger on bigger VMs.
The change is limited to the kexec shutdown path and keeps the serial
teardown wherever a cleanup callback may sleep.
