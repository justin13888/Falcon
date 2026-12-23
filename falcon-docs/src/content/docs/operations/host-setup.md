---
title: "Host setup and sizing"
status: draft
---

**Owns:** operator guidance for sizing and preparing the host (no source files)
**Related:** [deployment.md](deployment.md) (the container image), [backup-restore.md](backup-restore.md) (failure model, reliability targets), [../storage/encryption.md](../storage/encryption.md) (segments are already sealed at rest), [../storage/interface.md](../storage/interface.md) (disk monitor, watermark), [../stream/retention.md](../stream/retention.md) (the delete pattern the filesystem must tolerate), [../cv/pipeline.md](../cv/pipeline.md) (decode backend, sampling throttle), [../server/wiring.md](../server/wiring.md) (camera scale target), [../configuration.md](../configuration.md)

## Purpose

How much disk, CPU, and RAM a given camera count needs, and how to
prepare the host so Falcon's write pattern does not fight the storage
underneath it. This page exists so an operator can size an array before
buying it rather than after filling it.

## Design

### Storage sizing

Recording is **passthrough remuxing** — Falcon writes the camera's own
encoded bitstream into fMP4 segments and re-encodes nothing
([../stream/recording.md](../stream/recording.md)). Storage demand is
therefore the camera's configured bitrate, near-exactly, and is set at the
camera, not in Falcon.

The one formula:

```
GB/day per camera = bitrate_Mbit_s × 10.8
```

(1 Mbit/s = 0.125 MB/s = 10 800 MB/day = 10.8 GB/day.)

```
raw TB = cameras × bitrate_Mbit_s × 10.8 × continuous_days / 1000
```

**Worked example — 50 cameras, 4 Mbit/s, 30 days:**

| Step | Value |
|---|---|
| Per camera per day | 4 × 10.8 = **43.2 GB** |
| 50 cameras per day | **2.16 TB/day** |
| × 30 days retention | **64.8 TB** of footage |
| + encryption overhead | +57 bytes/segment — **negligible** (≈ 0.00003 %; a 2 s 4 Mbit/s segment is ~1 MB) |
| + fMP4 container overhead | ~1–2 % |
| + free-space headroom for `storage.evict_horizon` (1 h of writes, 90 GB here) and the sweeper's lag | +10 % |
| **Usable capacity required** | **≈ 73 TB** |

At RAID6 with 18 TB drives that is 4 data + 2 parity = **6 × 18 TB**
(72 TB usable — size up to 7 drives, or accept 29 days). Note the
requirement is *usable* capacity after RAID and after filesystem
reserve; `mkfs.ext4` reserves 5 % for root by default, which on a 73 TB
array is 3.6 TB of footage you will not get back
(`mkfs.ext4 -m 0` for a dedicated segment array).

Two multipliers people forget:

- **Retention is per camera** ([../stream/retention.md](../stream/retention.md)).
  Mixed policies (7 days on interior cameras, 90 on perimeter) change the
  sum; compute per camera and add.
- **Replicas multiply.** An asynchronous S3 replica
  ([../storage/redundancy.md](../storage/redundancy.md)) is a second full
  copy with its own cost, priced per GB-month plus egress on restore.

### CPU and RAM

The split that matters: **recording is nearly free, analysis is not.**

| Workload | Per camera | Notes |
|---|---|---|
| RTSP demux + remux + seal + write | **~2–4 % of one modern core** | no decode, no re-encode; XChaCha20-Poly1305 seals at GB/s ([benchmarks.md](benchmarks.md) `encryption/*`) |
| Analysis decode, CPU backend, 640x360 substream | a few % of one core: every access unit decoded, `detection.analysis_fps` = 5 converted | the substream keeps decode cheap; a camera without one decodes 1080p keyframes instead |
| ONNX inference (YOLO11n 320 INT8, CPU or OpenVINO EP) | on regions around tracked objects and motion only, shared across cameras by one batched pool | model- and scene-dependent; a static scene with nothing tracked infers nothing, and an object that settled is re-checked now and then |
| RAM | **~40–80 MB per camera** | segment buffers ([../architecture.md](../architecture.md)), demux state, HLS window |
| RAM, fixed | **~500 MB–1.5 GB** | process + ONNX Runtime + loaded model |

50 cameras recording-only: roughly **2 cores and 6 GB**. The same 50 with
CV on CPU decode: **12–20 cores** — which is why analysis has to get
cheaper per camera rather than move to a GPU (adr/0011, adr/0013).

These are order-of-magnitude planning figures. Measure your own with
`falcon-bench --scenario resources` and `--scenario cv`
([benchmarks.md](benchmarks.md)); commit the result as a baseline.

### Camera scale target

**8 × 1080p cameras with analysis on a 4-core CPU and no GPU**
(adr/0011). There is no hardware decode (adr/0013).

The bottleneck is **not** recording. Passthrough remuxing costs a few
percent of a core per camera, so a modest host records a hundred cameras
without effort — the tape drive is not the constraint. What limits camera
count is **decode for CV analysis**: every sampled keyframe must be fully
decoded to pixels before a detector can look at it, and H.264/H.265
decode is expensive. Two consequences worth internalizing:

1. **Cameras with CV disabled are almost free.** A node can carry its
   analyzed cameras and a further tail of record-only cameras.
2. **A substream is the lever with the most leverage.** A 640x360
   `substream_url` decodes at a small fraction of the 1080p main stream's
   cost; `detection.analysis_fps` then bounds how many decoded frames are
   converted and searched for motion, and inference runs only on motion
   regions (adr/0011). The `cpu-budget` benchmark measures the target
   ([benchmarks.md](benchmarks.md)).

Analysis decodes H.264 only; an H.265 camera records and streams but is
not analysed ([../cv/pipeline.md](../cv/pipeline.md) D7).

### Filesystem choice

**Use XFS or ext4 for the segment store.** XFS is the mild preference at
array scale (better parallel allocation, faster on very large
directories); ext4 is entirely adequate and more familiar.

**Copy-on-write filesystems — btrfs and ZFS — are a poor fit here and
need deliberate tuning if used at all.** Falcon's steady state is
write-once files that are never modified and then **deleted in bulk** by
the retention sweeper ([../stream/retention.md](../stream/retention.md)).
On a CoW filesystem that pattern fragments free space badly: every
segment is allocated fresh, whole prefixes are freed at once, and the
allocator progressively loses contiguous extents. Symptoms are gradual
write-latency creep and, on btrfs, an ENOSPC that arrives while `df`
still reports free space. If a CoW filesystem is required for other
reasons:

- **btrfs**: set `chattr +C` on the segment directory *before* any data
  lands in it (the flag only applies to files created after it is set),
  and schedule periodic `btrfs balance`.
- **ZFS**: give the segment dataset a large `recordsize` (1 M),
  `logbias=throughput`, and `atime=off`; keep the pool below ~80 % full.
  ZFS's own snapshot/send machinery is a legitimate reason to choose it —
  see Snapshots below for whether you actually need that.

**Do not use SMR drives.** Shingled-magnetic-recording drives overlap
tracks and must rewrite whole zones to service random or sustained
writes. Falcon writes continuously, forever, by design. An SMR array
performs acceptably until its CMR cache fills — typically hours to days
into a deployment — and then collapses to a fraction of its rated write
throughput, which presents as segments failing to flush, growing upload
latency, and eventually dropped footage. It is a well-known trap for
exactly this workload and it fails *late*, after the array is full of
data. Buy CMR, and verify the model number: SMR has been shipped
undisclosed in NAS-labelled drive lines.

Other filesystem settings worth setting on the segment array:

- `noatime` — every segment read would otherwise write a timestamp.
- `mkfs.ext4 -m 0` (or XFS, which has no equivalent reserve).
- Do not run the segment store on a network filesystem (NFS/SMB). Falcon
  fsyncs file and parent directory on close
  (`storage.fsync_on_write`, [../storage/backends.md](../storage/backends.md));
  network filesystems have their own durability semantics for that, and
  the S3 backend is the supported remote-storage path.

### Disk layout

**Split the metadata plane from the footage plane.**

| Data | Device | Why |
|---|---|---|
| SQLite (`database.url`, default `data/falcon.sqlite`) + WAL | **SSD/NVMe** | small (order of GB for millions of segment rows), but every recorded segment commits a row and every search query reads it. WAL commits are latency-sensitive and hostile to spinning rust. |
| Segments (`data/segments`) | **bulk array** (CMR HDD, RAID6/RAIDZ2) | large, sequential, throughput-bound |
| Config, models | either | small, read at boot |

### Write budget

Falcon has exactly **two** steady-state filesystem writers, and both are
config-relocatable:

| Writer | Path | Key |
|---|---|---|
| Segment bytes | `data/segments` | `storage.primary.root` |
| SQLite + its WAL | `data/falcon.sqlite` | `database.url` |

Nothing else writes to disk in steady state. Models are opened read-only at
boot ([../cv/models.md](../cv/models.md)); logs and traces go to
stdout/stderr with no file appender, so log durability belongs to the init
system or container runtime, not to Falcon; configuration is read once.
**Point those two keys at real storage and the boot device takes no
steady-state writes at all** — which is what makes an SD-card or eMMC boot
device viable under a service that records continuously.

LL-HLS does not change this. Partial segments are held in memory and served
from there; the only object written per segment is the finished segment,
exactly as before low latency existed ([../stream/hls.md](../stream/hls.md)
D1). Lowering `cameras.<label>.part_duration_seconds` costs CPU and RAM, and
never a disk write.

**On SD cards and eMMC.** These are the flash classes where the write budget
stops being an abstraction: they have small erase blocks, shallow
over-provisioning, and controllers whose wear levelling is far weaker than
an SSD's, so write amplification — a small logical write costing a whole
erase-block rewrite — is the failure mechanism that ends them. Two of
Falcon's defaults are worth reading with that in mind:

- `storage.fsync_on_write` (default `true`,
  [../storage/backends.md](../storage/backends.md) D7) fsyncs each sealed
  chunk and its parent directory on upload: one fsync pair per camera per
  `storage.chunk_duration` (60 s by default), not per 2 s segment
  (adr/0036). The open chunk accumulates in the never-fsynced spool
  (`storage.spool_dir`). **Leave it on**, and if the chunk store
  genuinely is on flash you care about, the answer is to move the chunk
  store, not to disable the durability guarantee.
- The metadata plane is the one that writes small and often: one
  committed fragment-index row per segment, about 0.5 rows/s per camera,
  ~4 commits/s for eight cameras. SQLite runs `synchronous=NORMAL` in WAL
  ([../db/repositories.md](../db/repositories.md) D1), so a commit does
  not fsync; the WAL is synced at checkpoints. `database.wal_autocheckpoint_pages`
  and `database.journal_size_limit_bytes` (D9) bound how much the WAL
  rewrites and how often it syncs; raising the page threshold trades a
  longer WAL replay after an unclean stop for fewer checkpoint rewrites.

The honest summary for an edge box: put SQLite on the best flash in the
machine — an NVMe or SATA SSD if one exists — and the segments wherever the
capacity is. If the *only* storage is the eMMC the system boots from,
Falcon will run, but the metadata plane's commit cadence is what will
consume that device's endurance, and that should be a decision made
knowingly rather than discovered.

Why the split matters beyond speed:

- **Failure isolation.** The two planes are already not transactionally
  coupled ([backup-restore.md](backup-restore.md)); putting them on
  separate devices means losing the array does not take the database with
  it, and a corrupt database does not require touching 70 TB of footage.
- **The array can fill.** Retention is designed to keep the segment store
  near its watermark. If SQLite lives on the same filesystem, the WAL
  competes with footage for the last free gigabytes — and a database that
  cannot write is a server that cannot record, which is a far worse
  failure than a full footage array.
- **Backup asymmetry.** The database is small enough to `VACUUM INTO` on
  a schedule ([backup-restore.md](backup-restore.md) D1); the array is
  not. Separate devices make separate backup cadences natural.

Point both at their devices explicitly in config rather than relying on
the default `data/` layout, and mount them as separate volumes into the
container ([deployment.md](deployment.md) A1).

### Encryption: LUKS is optional

**Falcon already encrypts segments at rest** with XChaCha20-Poly1305 under
per-camera, per-day data keys wrapped by the master key
([../storage/encryption.md](../storage/encryption.md)).
Footage on a stolen or RMA'd drive is unreadable without
`FALCON_MASTER_KEY`. **Full-disk encryption is therefore defense in depth,
not a requirement.**

What LUKS adds that application-level segment encryption does not:

| Covered by Falcon's segment encryption | Covered only by LUKS |
|---|---|
| Segment bodies | **The SQLite database** — camera names, timestamps, detection labels and bounding boxes, user records, and the full recording index |
| — | **The config TOML** — camera RTSP URLs and credentials, S3 keys, OIDC client settings |
| — | Object **keys and metadata** (not encrypted by the decorator — [../storage/encryption.md](../storage/encryption.md) `list`/`head` pass through) |
| — | Logs, temp files, swap |

That middle column is not trivia: the database alone is a detailed
movement record of everyone the cameras saw, and the config file commonly
holds working camera passwords. If the threat model includes physical
drive theft, **LUKS on the SSD holding the database and config is the
higher-value target — more so than on the footage array**, which Falcon
already protects.

Cost of stacking both: LUKS with AES-NI runs at several GB/s per core and
is not a throughput problem at 2 TB/day, but it is not free either — expect
a few percent of a core per sustained GB/s, plus the same cost again on
read for playback and CV. Double-encrypting the segment array (LUKS
underneath Falcon's own sealing) pays that cost for a plane already
protected. A defensible layout: **LUKS on the SSD, plaintext on the array,
Falcon encryption on.**

Operational cost is the real one: a LUKS volume needs its passphrase or
keyfile at every boot, so an unattended reboot needs `crypttab` with a
keyfile, TPM binding (`systemd-cryptenroll`), or network-bound decryption
(Clevis/Tang). A recorder that will not come back up unattended after a
power cut has traded availability for confidentiality — decide that
deliberately.

### Snapshots

**Filesystem snapshots are not needed for normal operation.** The design
is retention plus replicas: footage ages out on a schedule
([../stream/retention.md](../stream/retention.md)) and off-site durability
comes from encrypted asynchronous S3 replicas
([../storage/redundancy.md](../storage/redundancy.md)). A snapshot of a
segment store is a snapshot of data that is append-only and scheduled for
deletion — it protects against an edit that never happens, and it
actively fights the retention sweeper by pinning blocks the operator
believes were freed. On a full array, snapshots are how you run out of
space while `du` says you should not have.

Snapshots earn their keep in exactly one case: the operator specifically
wants **point-in-time rollback** — recovery from an operator mistake
(a retention policy set to 1 day by accident, a wrong bulk delete) or
ransomware. If that is a stated requirement, snapshot the **SSD holding
the database and config**, where snapshots are cheap and the rollback is
meaningful, and keep them short-lived (hours to days) on the segment
array if at all.

Either way, snapshots are the operating system's job, not Falcon's
([backup-restore.md](backup-restore.md) D3): an application that snapshots
its own storage is trusting the failure domain it is meant to survive.

### Host checklist

- Kernel: any current LTS. linux/amd64 glibc ([deployment.md](deployment.md) A1).
- **NTP/chrony synchronized.** Segment timestamps, retention cut-offs, and
  HLS playlist timing all key off wall clock; a drifting clock produces
  playback gaps and premature deletion.
- File descriptor limit raised (`LimitNOFILE=65535` / compose `ulimits`):
  each camera holds an RTSP socket plus open segment files, and each HLS
  viewer holds more.
- `vm.dirty_ratio` / `vm.dirty_background_ratio` left at defaults unless
  measured — large dirty caches turn segment flushes into latency spikes.
- Monitor `falcon_storage_disk_available_bytes{root}`
  ([../core/observability.md](../core/observability.md)) and alert *above*
  `storage.disk_min_free_bytes`: eviction
  ([../stream/retention.md](../stream/retention.md)) keeps more than that free
  while footage is what fills the disk. Worked Prometheus rules, for that
  (`FalconDiskFreeLow`) and for event footage being evicted
  (`FalconEventFootageEvicted`), ship at `deploy/dev/prometheus-rules.yaml`
  and are loaded by the development stack's Prometheus
  ([deployment.md](deployment.md)); copy them and raise the first's threshold
  together with the setting.

## Decisions

- **D1 — XFS or ext4 for the segment store; CoW filesystems discouraged.**
  Falcon's access pattern is sequential write-once plus bulk delete, which
  is the pattern extent-based filesystems are best at and the one CoW
  allocators handle worst. Recommending a filesystem is a support
  commitment ([../philosophy.md](../philosophy.md) T4), so the list is
  two entries. Rejected: recommending btrfs/ZFS by default (fragmentation
  and free-space accounting surprises under the retention sweeper),
  and declining to recommend anything (leaves every operator to
  rediscover the same failure).
- **D2 — SQLite on SSD, segments on bulk storage, as separate devices.**
  The two planes have opposite access profiles and independent failure
  consequences, and the segment array is *designed* to run near full —
  which is precisely the condition under which a shared WAL starts
  failing. Rejected: a single volume for both (simpler to deploy, and the
  failure mode is a recorder that stops recording because the footage
  disk filled).
- **D3 — LUKS is optional defense in depth, not a prerequisite.** Segment
  bodies are already sealed ([../storage/encryption.md](../storage/encryption.md)),
  so mandating full-disk encryption would impose a boot-time unlock
  dependency — and an availability risk on unattended restart — for a plane
  that is already protected. What LUKS uniquely covers is the database and
  config, so the guidance targets the SSD rather than the array. Rejected:
  requiring LUKS (availability cost, no gain on footage), and staying
  silent about it (the database's sensitivity is genuinely
  under-appreciated).
- **D4 — Sizing is documented as formulas, not as a calculator or a
  capacity planner in the product.** An operator sizes an array once,
  before buying it, with a spreadsheet. Rejected: a `falcon size`
  subcommand (a build-time dependency on assumptions that change per
  install) and a web calculator (unmaintainable, and wrong the moment a
  camera's bitrate changes).

## Assumptions

- **A1** — Cameras are configured with a fixed or near-fixed bitrate.
  Variable-bitrate cameras with scene-driven swings can exceed the sizing
  above during busy periods; size on the configured maximum, not the
  observed average.
- **A2** — CPU/RAM per-camera figures are planning estimates from the
  shape of the pipeline, not committed measurements. The authoritative
  numbers for a given host come from `falcon-bench` baselines
  ([benchmarks.md](benchmarks.md)).
- **A3** — The camera target assumes analysis on every camera through an
  H.264 substream at the default `detection.analysis_fps` (5). Lowering
  the rate, or disabling detection on a subset, raises the ceiling.
- **A5** — Flash endurance is not modelled. The write-budget section above
  names the mechanism and the cadence; it does not translate them into a
  drive-lifetime figure, because that needs the specific device's erase
  block size, over-provisioning, and controller behaviour, none of which a
  document can assume. No endurance number is claimed anywhere.
- **A4** — One Falcon process per host. There is no multi-node
  coordination; scaling past a node's ceiling means another node with its
  own camera set and its own storage.

## Current deviations

- **V1 — The camera target is unmeasured.** No committed `falcon-bench`
  baseline demonstrates it; the CPU-budget benchmark is the gate that will
  (adr/0011). No measured numbers are claimed here.
- *(V3 was withdrawn with NVDEC (adr/0013). Number retired, never
  reused.)*
