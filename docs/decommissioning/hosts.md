# Decommission Managed Hosts and DPUs

Use this workflow to return a managed host to
a pre-ingestion baseline. After the host reaches
`Decommissioning/Decommissioned`, force-delete it to remove the control-plane
records.

This procedure uses `nico-admin-cli` against the Core gRPC API.

## Prerequisites

- The site must be able to reach the managed host.
- Make sure to save relevant credentials and know their factory default values before performing decommissioning in case of an error:
  - Host and DPU UEFI passwords
  - Host and DPU BMC credentials
  - Site-wide credentials
- Release any instance and ensure the managed host has reached the `Ready` state. Hosts are already sanitized by NICo during the process of returning to `Ready`.
- The site must set `bmc_backend = "drivers"`. Decommissioning is refused under the default `libredfish` backend, because it wipes DPU storage through the drivers backend.
- No DPU on the host may be BlueField-4. The drivers backend cannot wipe BlueField-4 storage, so decommissioning refuses those hosts. A DPU whose model cannot be identified also blocks decommissioning.

## Start decommissioning

Start the workflow with the stable host machine ID:

```bash
nico-admin-cli -a <api-url> managed-host decommission <host-machine-id>
```

**Expected result**: The command records the request and returns. The host
leaves `Ready` and enters `Decommissioning`.

## Monitor decommissioning

```bash
nico-admin-cli -a <api-url> managed-host show <host-machine-id>
```

**Expected result**: Successful decommissioning ends in `Decommissioning/Decommissioned`.
If progress stops or errors persist, refer to [Troubleshooting](index.md#troubleshooting).

### Unsupported Power Cycle

On older builds without the [Supermicro power-action check](https://github.com/dsx-ai-factory/infra-controller/pull/8501)
or [unsupported-action fallback](https://github.com/dsx-ai-factory/infra-controller/pull/8336),
decommissioning can remain in `PowerCyclingHost` when the BMC lacks an
AC power-cycle action. Builds containing both fixes check advertised support
and continue with `ForceOff` followed by `On` when AC power cycle is unsupported.
[Issue #7928](https://github.com/dsx-ai-factory/infra-controller/issues/7928)
tracks the remaining real-hardware confirmation; the
[simulated verification passed](https://github.com/dsx-ai-factory/infra-controller/issues/7928#issuecomment-6612952286).

If the symptom persists on a build containing both fixes, record the model,
BMC firmware, NICo revision, advertised actions, and failed request for the
hardware and lifecycle owners. A successful manual power action alone does
not establish that the remaining decommission steps have completed.

## What the workflow changes

NICo performs these operations in order:

1. Suppresses Site Explorer for the host BMC and every DPU BMC. Site Explorer will skip these endpoints during periodic exploration to avoid instability and authentication lockout.
1. Disables host BMC lockdown. NICo restarts Supermicro hosts after disabling
   lockdown; other supported vendors continue without that restart.
1. Unlocks managed SuperNICs and waits for them to report an unlocked state.
1. Resets the host BIOS/UEFI settings to factory defaults.
1. Clears the host UEFI administrator password. If the platform schedules a
   Redfish job, NICo restarts the host and waits for the job to complete.
1. Stages an eMMC and NVMe wipe on every DPU BMC, then restarts each DPU so the
   wipe runs before DPF resources are removed. NICo waits for the restart to
   settle (`dpu_wait_time`), which is a time-based check and not a confirmed
   wipe-completion signal. Only BlueField-3 DPUs managed through the `drivers`
   BMC backend support the wipe. BlueField-4 DPUs and the default `libredfish`
   backend skip the wipe and the restart, and log a warning.
1. Deletes the host's DPF resources when DPF provisioned the host. This starts
   only after every DPU has finished its wipe restart. NICo waits until the
   DPUNode, every DPUDevice, and every DPU resource are gone before it deletes
   the host's BMC credential Secrets and continues.
1. Stages the DPU UEFI variable reset on every DPU BMC, then restarts each DPU
   so UEFI applies the reset. NICo waits for the restart to
   settle (`dpu_wait_time`).
1. Suppresses DHCP for host and DPU OOB
   interfaces, then power cycles the machine. DHCP Request packets coming from these interface MACs are dropped.
   NICo waits for the host's OOB suppression to be acknowledged. It does not wait for the DPUs' OOB suppressions, because their storage was wiped and they have no OS.
1. Suppresses DHCP for the host and DPU BMC interfaces.
1. Factory-resets the host BMC and every DPU BMC.
1. Deletes the managed host's per-device secrets and convergence records.
1. Stops in `Decommissioning/Decommissioned`.

## Resulting state

The workflow aims for the following state:

| Component | Intended state |
| --- | --- |
| Host BIOS/UEFI settings | Factory defaults |
| Host UEFI administrator password | Empty |
| Host and DPU BMCs | Factory defaults |
| SuperNIC lockdown | Unlocked |
| DPU UEFI variables | Reset to defaults |
| DPU eMMC and NVMe storage | Wiped (BlueField-3 on the `drivers` BMC backend only) |

NICo suppresses discovery and responses from its own DHCP service for the
device's associated interfaces until you remove the suppressions with force-delete.
Endpoints can remain reachable if they use static IP addresses or receive an
address from an external DHCP server. Complete any required network changes or
physical hardware removal before force-deleting the device records.

### DPU reset limitations

Decommissioning follows the BlueField factory reset procedure only as far as
Redfish allows. It does not install an operating system on the DPU, so a DPU
that is not wiped keeps its installed image until the next ingestion
reinstalls it.

- NICo does not reset the DPU NIC firmware configuration (the NIC TLV
  reset). Reset it out of band if you need it.
- NICo does not explicitly clear a DPU UEFI password. DPU UEFI password
  behavior can be platform-specific. Make sure the DPU UEFI password is known
  before running decommissioning.
- A DPU that left DPF is not cleaned by DPF. NICo performs the reset above
  after it deletes the DPF resources.

## After decommissioning

When the managed host reaches `Decommissioning/Decommissioned`, remove its
control-plane records with the command in
[Force-delete after decommissioning](index.md#force-delete-after-decommissioning).

If the hardware is still physically present, Site Explorer ingests it from the
reset state. If the hardware is not present, it does not come back and those
records are gone.
