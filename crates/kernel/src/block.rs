//! S12 slice 1 — block device layer skeleton (host-testable, `core`-only).
//!
//! The roadmap's block layer: a device contract, a bounded request queue
//! with explicit completion/error reporting, and a basic read benchmark.
//! No hardware backend and no guest wiring this slice — the point is to
//! pin the failure model on the host before an NVMe driver (S13) can lean
//! on it.
//!
//! Failure model (fail-closed, never panics):
//! - `block_size == 0` → [`BlockError::InvalidGeometry`].
//! - Transfer buffer length `!= block_size` → [`BlockError::BufferSize`]
//!   (whole-block transfers only this slice; partial I/O arrives with the
//!   real driver if it is ever needed).
//! - `lba >= block_count` or `start_lba + offset` overflow →
//!   [`BlockError::OutOfRange`] (no mutation).
//! - Queue full → [`BlockError::QueueFull`] (pending requests untouched).
//! - Duplicate request id still queued → [`BlockError::DuplicateId`]
//!   (pending requests untouched; ids identify completions so reuse would
//!   make the completion stream ambiguous).
//!
//! Execution is synchronous this slice: [`RequestQueue::execute_next`] pops
//! one request, performs it against the device, and returns the
//! [`Completion`] (including the device error). Duplicate-id rejection only
//! covers requests still queued, so reusing an id after its request has been
//! popped is legal *because* execution is synchronous: the id is never in
//! flight once popped. Asynchronous completion (real-device sprint) cannot
//! keep that guarantee. It must either draw monotonic ids from a
//! kernel-controlled source or track an in-flight set, otherwise a
//! pop-then-resubmit race makes the completion stream ambiguous. The async
//! migration therefore tightens the id contract; it is not a drop-in change
//! behind the same API.
//!
//! The benchmark is a harness, not a performance claim: it measures one
//! read per iteration against a caller-supplied clock and reduces per-op
//! deltas through [`crate::latency`]. A RAM-disk host run is a correctness
//! check for the harness; published storage numbers wait for real hardware.

use baseos_boot_info::{write_str, write_u64_dec};

use crate::latency::{LatencySamples, LatencyStats};

/// Block size pinned for this slice (whole-block transfers only).
pub const BLOCK_SIZE: usize = 512;

/// Maximum in-flight requests in a [`RequestQueue`].
pub const MAX_REQUESTS: usize = 8;

/// Block-layer failure (never panics; no mutation on refuse).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockError {
    /// Device reported zero block size (degenerate geometry).
    InvalidGeometry,
    /// Transfer buffer length does not equal the device block size.
    BufferSize,
    /// Block index outside `[0, block_count)`.
    OutOfRange,
    /// Request queue is full.
    QueueFull,
    /// Request id already pending in the queue.
    DuplicateId,
    /// A caller-supplied transport refused the transfer (e.g. a live NVMe
    /// queue submit/timeout). The proof treats it as a device failure and
    /// fails closed; the transport keeps the precise error.
    Device,
    /// A benchmark run asked for zero operations, so it produced no latency
    /// population to reduce. Reported instead of fabricating an empty result.
    EmptyRun,
    /// A [`DirectSource`] returned different bytes to the copy and direct arms
    /// of [`compare_direct_io`] for the same LBA. The harness requires both arms
    /// to observe identical content, so this fails closed instead of counting a
    /// correct-length but wrong-content view as a successful direct read.
    ContentMismatch,
}

/// Read or write request kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestOp {
    /// Read one block into the caller buffer.
    Read,
    /// Write one block from the caller buffer.
    Write,
}

/// Queued request descriptor (the transfer buffer is caller-owned).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Request {
    /// Caller-chosen id, echoed on the [`Completion`].
    ///
    /// Must be unique among *pending* requests. Reuse after the request has
    /// been popped is slice-1-only (synchronous execution); an async driver
    /// needs monotonic kernel-issued ids or an in-flight set (see module
    /// docs).
    pub id: u64,
    /// Read or write.
    pub op: RequestOp,
    /// Target block index.
    pub lba: u64,
}

/// Completed request: id/op/lba echo plus the device result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Completion {
    /// Id of the originating [`Request`].
    pub id: u64,
    /// Read or write.
    pub op: RequestOp,
    /// Target block index.
    pub lba: u64,
    /// Device outcome (error is reported, not swallowed).
    pub result: Result<(), BlockError>,
}

impl Completion {
    /// `true` when the device reported success.
    #[must_use]
    pub fn is_ok(&self) -> bool {
        self.result.is_ok()
    }
}

/// One block device: geometry plus whole-block read/write.
pub trait BlockDevice {
    /// Block size in bytes (must be > 0 for any transfer to succeed).
    fn block_size(&self) -> usize;

    /// Total addressable blocks.
    fn block_count(&self) -> u64;

    /// Read block `lba` into `buf` (length must equal [`Self::block_size`]).
    fn read_block(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError>;

    /// Write `buf` (length must equal [`Self::block_size`]) to block `lba`.
    fn write_block(&mut self, lba: u64, buf: &[u8]) -> Result<(), BlockError>;
}

/// Shared geometry/bounds check for [`BlockDevice`] implementations.
///
/// Returns `Err` without touching the device: [`BlockError::InvalidGeometry`]
/// for a zero block size, [`BlockError::BufferSize`] for a non-whole-block
/// transfer, [`BlockError::OutOfRange`] for `lba >= block_count`.
pub fn validate_access(
    block_size: usize,
    block_count: u64,
    lba: u64,
    buf_len: usize,
) -> Result<(), BlockError> {
    if block_size == 0 {
        return Err(BlockError::InvalidGeometry);
    }
    if buf_len != block_size {
        return Err(BlockError::BufferSize);
    }
    if lba >= block_count {
        return Err(BlockError::OutOfRange);
    }
    Ok(())
}

/// Fixed-capacity in-memory block device used for host correctness tests.
#[derive(Debug)]
pub struct RamDisk<const BLOCKS: usize> {
    data: [[u8; BLOCK_SIZE]; BLOCKS],
}

impl<const BLOCKS: usize> Default for RamDisk<BLOCKS> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const BLOCKS: usize> RamDisk<BLOCKS> {
    /// Zero-filled disk with `BLOCKS` blocks.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            data: [[0; BLOCK_SIZE]; BLOCKS],
        }
    }

    /// Block bytes by index (`None` when out of range).
    #[must_use]
    pub fn block(&self, lba: u64) -> Option<&[u8]> {
        let idx = usize::try_from(lba).ok()?;
        self.data.get(idx).map(|b| b.as_slice())
    }
}

impl<const BLOCKS: usize> BlockDevice for RamDisk<BLOCKS> {
    fn block_size(&self) -> usize {
        BLOCK_SIZE
    }

    fn block_count(&self) -> u64 {
        BLOCKS as u64
    }

    fn read_block(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        validate_access(self.block_size(), self.block_count(), lba, buf.len())?;
        let idx = usize::try_from(lba).map_err(|_| BlockError::OutOfRange)?;
        let block = self.data.get(idx).ok_or(BlockError::OutOfRange)?;
        buf.copy_from_slice(block);
        Ok(())
    }

    fn write_block(&mut self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        validate_access(self.block_size(), self.block_count(), lba, buf.len())?;
        let idx = usize::try_from(lba).map_err(|_| BlockError::OutOfRange)?;
        let block = self.data.get_mut(idx).ok_or(BlockError::OutOfRange)?;
        block.copy_from_slice(buf);
        Ok(())
    }
}

/// Queue counters (saturating; the queue never wraps a count).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueStats {
    /// Requests accepted by [`RequestQueue::submit`].
    pub submitted: u64,
    /// Requests executed (successful or not).
    pub completed: u64,
    /// Executed requests whose device call returned `Err`.
    pub failed: u64,
}

/// Bounded FIFO request queue with explicit completion handling.
#[derive(Debug)]
pub struct RequestQueue {
    pending: [Option<Request>; MAX_REQUESTS],
    head: usize,
    len: usize,
    submitted: u64,
    completed: u64,
    failed: u64,
}

impl Default for RequestQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl RequestQueue {
    /// Empty queue.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            pending: [None; MAX_REQUESTS],
            head: 0,
            len: 0,
            submitted: 0,
            completed: 0,
            failed: 0,
        }
    }

    /// Queued requests not yet executed.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// `true` when nothing is queued.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// `true` when at [`MAX_REQUESTS`].
    #[must_use]
    pub const fn is_full(&self) -> bool {
        self.len == MAX_REQUESTS
    }

    /// Lifetime counters.
    #[must_use]
    pub const fn stats(&self) -> QueueStats {
        QueueStats {
            submitted: self.submitted,
            completed: self.completed,
            failed: self.failed,
        }
    }

    /// Append `req` in FIFO order.
    ///
    /// Fails closed with no mutation on a full queue or an id that is
    /// already pending: ids identify completions, so reuse is ambiguous.
    pub fn submit(&mut self, req: Request) -> Result<(), BlockError> {
        if self.pending.iter().flatten().any(|r| r.id == req.id) {
            return Err(BlockError::DuplicateId);
        }
        if self.len == MAX_REQUESTS {
            return Err(BlockError::QueueFull);
        }
        let tail = (self.head + self.len) % MAX_REQUESTS;
        self.pending[tail] = Some(req);
        self.len += 1;
        self.submitted = self.submitted.saturating_add(1);
        Ok(())
    }

    /// Remove and return the oldest pending request.
    ///
    /// Private: only [`Self::execute_next`] may dequeue, so every popped
    /// request flows through the completion/[`QueueStats`] accounting path.
    /// A public bare dequeue would let a caller silently swallow a pending
    /// request without a [`Completion`] (REVIEW #1038 F2).
    fn pop(&mut self) -> Option<Request> {
        if self.len == 0 {
            return None;
        }
        let req = self.pending[self.head].take();
        self.head = (self.head + 1) % MAX_REQUESTS;
        self.len -= 1;
        req
    }

    /// Execute the oldest request against `dev` and report its completion.
    ///
    /// `buf` is the caller-owned transfer buffer for this one request:
    /// reads fill it, writes copy from it. Returns `None` when the queue is
    /// empty. A device error is returned as `Some(Completion { .. })` with
    /// `result` set and counted in [`QueueStats::failed`] — the request is
    /// consumed either way.
    pub fn execute_next<D: BlockDevice>(
        &mut self,
        dev: &mut D,
        buf: &mut [u8],
    ) -> Option<Completion> {
        self.execute_next_with(buf, |op, lba, buf| match op {
            RequestOp::Read => dev.read_block(lba, buf),
            RequestOp::Write => dev.write_block(lba, buf),
        })
    }

    /// Execute the oldest request against a caller-supplied accessor.
    ///
    /// `exec` performs exactly one whole-block transfer (`op`/`lba`/`buf`) and
    /// reports the device result. This lets a caller drive the queue over a
    /// transport that cannot implement [`BlockDevice`] directly — e.g. a live
    /// NVMe I/O queue whose `submit` needs `&mut self` on both the queue and
    /// its MMIO window (S13 slice8). Accounting and completion semantics are
    /// identical to [`Self::execute_next`].
    pub fn execute_next_with<F>(&mut self, buf: &mut [u8], mut exec: F) -> Option<Completion>
    where
        F: FnMut(RequestOp, u64, &mut [u8]) -> Result<(), BlockError>,
    {
        let req = self.pop()?;
        let result = exec(req.op, req.lba, buf);
        self.completed = self.completed.saturating_add(1);
        if result.is_err() {
            self.failed = self.failed.saturating_add(1);
        }
        Some(Completion {
            id: req.id,
            op: req.op,
            lba: req.lba,
            result,
        })
    }
}

/// Basic read-benchmark result (harness output, not a performance claim).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BenchResult {
    /// Reads attempted.
    pub iterations: u64,
    /// Bytes transferred (`iterations * block_size`).
    pub bytes: u64,
    /// Caller-clock units elapsed across the whole run.
    pub elapsed: u64,
    /// `bytes / elapsed` when `elapsed > 0`; `None` for a zero-tick run
    /// (throughput is undefined, so it is not fabricated).
    pub bytes_per_tick: Option<u64>,
    /// Per-read latency reduction (`None` only for a zero-iteration run).
    pub latency: Option<LatencyStats>,
}

impl BenchResult {
    /// Throughput scaled by 1000 (`bytes * 1000 / elapsed`), or `0` when
    /// `elapsed == 0` (undefined). Scaling keeps a sub-byte-per-tick result
    /// visible instead of truncating to zero (REVIEW #1040 nit: a single
    /// formula, not a duplicate of the gate's arithmetic).
    #[must_use]
    pub fn rate_per_1000_ticks(&self) -> u64 {
        (u128::from(self.bytes) * 1000)
            .checked_div(u128::from(self.elapsed))
            .unwrap_or(0) as u64
    }
}

/// Read `iterations` blocks starting at `start_lba`, wrapping within the
/// device's block range, and measure per-read latency plus total elapsed.
///
/// `buf` must be exactly one block (`block_size` bytes). Aborts on the first
/// device error (harness integrity over partial data). `clock` is any
/// monotonic tick source (`rdtsc` in the guest, a counter on the host).
///
/// A zero-block device always refuses (`OutOfRange`), even when `iterations` is
/// zero: zero geometry is a hard configuration fault, not an empty run. A
/// positive-geometry zero-iteration run is empty and does not validate
/// `start_lba` (nothing is read).
pub fn bench_reads<D: BlockDevice, C: FnMut() -> u64>(
    dev: &D,
    start_lba: u64,
    iterations: u64,
    buf: &mut [u8],
    clock: C,
) -> Result<BenchResult, BlockError> {
    bench_reads_with(
        dev.block_size(),
        dev.block_count(),
        start_lba,
        iterations,
        buf,
        |lba, buf| dev.read_block(lba, buf),
        clock,
    )
}

/// [`bench_reads`] over a caller-supplied whole-block read accessor.
///
/// The accessor form lets a transport that needs `&mut self` (a live NVMe
/// queue) share the exact bounds/refusal/timing logic instead of duplicating
/// it. The contract is otherwise identical: one block per iteration, first
/// error aborts, zero geometry refuses.
pub fn bench_reads_with<F, C>(
    block_size: usize,
    block_count: u64,
    start_lba: u64,
    iterations: u64,
    buf: &mut [u8],
    mut read: F,
    mut clock: C,
) -> Result<BenchResult, BlockError>
where
    F: FnMut(u64, &mut [u8]) -> Result<(), BlockError>,
    C: FnMut() -> u64,
{
    if block_size == 0 {
        return Err(BlockError::InvalidGeometry);
    }
    if buf.len() != block_size {
        return Err(BlockError::BufferSize);
    }
    if block_count == 0 {
        return Err(BlockError::OutOfRange);
    }
    if iterations == 0 {
        return Ok(BenchResult {
            iterations: 0,
            bytes: 0,
            elapsed: 0,
            bytes_per_tick: None,
            latency: None,
        });
    }
    if start_lba >= block_count {
        return Err(BlockError::OutOfRange);
    }

    let mut samples = LatencySamples::new();
    let run_start = clock();
    let mut i = 0u64;
    while i < iterations {
        let offset = i % block_count;
        let lba = start_lba
            .checked_add(offset)
            .ok_or(BlockError::OutOfRange)?
            % block_count;
        let op_start = clock();
        read(lba, buf)?;
        let op_end = clock();
        samples.record(op_end.saturating_sub(op_start));
        i += 1;
    }
    let elapsed = clock().saturating_sub(run_start);
    let bytes = iterations.saturating_mul(block_size as u64);

    Ok(BenchResult {
        iterations,
        bytes,
        elapsed,
        bytes_per_tick: bytes.checked_div(elapsed),
        latency: samples.reduce(),
    })
}

/// Result of an I/O scheduling comparison (S15 slice1).
///
/// Both arms issue the identical read workload (same LBA sequence, same
/// byte count) over the same caller-supplied accessor; only the
/// submission/execution interleaving differs. The harness reports both
/// [`BenchResult`]s so a caller can compare depth trade-offs on measured
/// ticks. It is a harness, not a performance claim.
///
/// Timing caveat: the batched arm is fully synchronous — it submits up to
/// `depth` requests, then drains them with no overlap — so its `elapsed` and
/// `bytes_per_tick` include submission and extra clock calls. The two arms are
/// therefore NOT comparable field-by-field (the batched arm reads slower by
/// construction); only the issued work (LBA sequence, byte count, per-op
/// latency count) is comparable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScheduleCompare {
    /// One read issued and completed before the next (`bench_reads_with`).
    pub sequential: BenchResult,
    /// Up to `depth` reads submitted before any is executed, then drained
    /// FIFO through a [`RequestQueue`].
    pub batched: BenchResult,
    /// Queue depth used for the batched arm (`1..=MAX_REQUESTS`).
    pub depth: u64,
}

/// Compare sequential vs batched issuance of the same read workload
/// (S15 slice1, host-verifiable).
///
/// The sequential arm is exactly [`bench_reads_with`]. The batched arm fills
/// a [`RequestQueue`] with up to `depth` reads, drains them in FIFO order
/// (each `read` still performs one whole-block transfer into `buf`), then
/// repeats until `iterations` reads have run. Because execution is
/// synchronous, reusing ids `0..batch` after a drain is legal (the previous
/// batch is fully popped first).
///
/// Refusals mirror [`bench_reads_with`] plus a depth gate: `depth == 0` or
/// `depth > MAX_REQUESTS` returns [`BlockError::OutOfRange`] rather than
/// silently clamping, so a caller's requested depth is honest. The first
/// device error aborts the run.
#[allow(clippy::too_many_arguments)]
pub fn compare_io_schedule<F, C>(
    block_size: usize,
    block_count: u64,
    start_lba: u64,
    iterations: u64,
    depth: u64,
    buf: &mut [u8],
    mut read: F,
    mut clock: C,
) -> Result<ScheduleCompare, BlockError>
where
    F: FnMut(u64, &mut [u8]) -> Result<(), BlockError>,
    C: FnMut() -> u64,
{
    if depth == 0 || depth > MAX_REQUESTS as u64 {
        return Err(BlockError::OutOfRange);
    }

    let sequential = bench_reads_with(
        block_size,
        block_count,
        start_lba,
        iterations,
        buf,
        &mut read,
        &mut clock,
    )?;

    if iterations == 0 {
        return Ok(ScheduleCompare {
            sequential,
            batched: BenchResult {
                iterations: 0,
                bytes: 0,
                elapsed: 0,
                bytes_per_tick: None,
                latency: None,
            },
            depth,
        });
    }

    let mut queue = RequestQueue::new();
    let mut samples = LatencySamples::new();
    let run_start = clock();
    let mut done = 0u64;
    while done < iterations {
        let batch = core::cmp::min(depth, iterations - done);
        let mut k = 0u64;
        while k < batch {
            let offset = done.checked_add(k).ok_or(BlockError::OutOfRange)?;
            let lba = start_lba
                .checked_add(offset)
                .ok_or(BlockError::OutOfRange)?
                % block_count;
            queue.submit(Request {
                id: k,
                op: RequestOp::Read,
                lba,
            })?;
            k += 1;
        }
        let mut drained = 0u64;
        while drained < batch {
            let op_start = clock();
            let completion = queue
                .execute_next_with(buf, |_, lba, b| read(lba, b))
                .ok_or(BlockError::OutOfRange)?;
            let op_end = clock();
            completion.result?;
            samples.record(op_end.saturating_sub(op_start));
            drained += 1;
        }
        done += batch;
    }
    let elapsed = clock().saturating_sub(run_start);
    let bytes = iterations.saturating_mul(block_size as u64);
    let latency = samples.reduce().ok_or(BlockError::EmptyRun)?;

    Ok(ScheduleCompare {
        sequential,
        batched: BenchResult {
            iterations,
            bytes,
            elapsed,
            bytes_per_tick: bytes.checked_div(elapsed),
            latency: Some(latency),
        },
        depth,
    })
}

/// Reference per-tick completion budget `K` for the S15 slice2 deferred arm.
///
/// The deferred arm releases at most this many completions per explicit
/// tick-boundary [`CompletionQueue::release`] call. It is an injected, declared
/// harness constant, not a measured device property: the host has no interrupt
/// to coalesce, so `K` is chosen, not observed (see
/// [`compare_completion_delivery`]).
///
/// This is a reference value, **not** an API default: every caller passes its
/// own `release_budget` (`K`), and the harness tests pin this constant.
pub const DEFERRED_RELEASE_BUDGET: u64 = 2;

/// Host stand-in for a device completion queue (S15 slice2).
///
/// Submission performs the whole-block transfer immediately (the host models no
/// device latency) and enqueues the resulting [`Completion`]. Delivery to a
/// consumer is decoupled from submission and happens only on an explicit drain:
///
/// - [`Self::poll_one`] hands back exactly one completion (the polling arm);
/// - [`Self::release`] hands back at most a caller-declared budget `K` when the
///   kernel processes a tick boundary (the deferred / interrupt stand-in).
///
/// Entries are delivered in FIFO submission order. This models queue mechanics
/// only; it does not model overlap or latency, and is not a performance claim.
#[derive(Debug)]
pub struct CompletionQueue {
    pending: [Option<Completion>; MAX_REQUESTS],
    head: usize,
    len: usize,
    submitted: u64,
    delivered: u64,
}

impl Default for CompletionQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl CompletionQueue {
    /// Empty completion queue.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            pending: [None; MAX_REQUESTS],
            head: 0,
            len: 0,
            submitted: 0,
            delivered: 0,
        }
    }

    /// Completions queued but not yet delivered.
    #[must_use]
    pub const fn pending(&self) -> usize {
        self.len
    }

    /// `true` when no completion is waiting.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// `true` when the queue holds [`MAX_REQUESTS`] completions.
    #[must_use]
    pub const fn is_full(&self) -> bool {
        self.len == MAX_REQUESTS
    }

    /// `(submitted, delivered)` lifetime counters (saturating).
    #[must_use]
    pub const fn counts(&self) -> (u64, u64) {
        (self.submitted, self.delivered)
    }

    /// Perform one whole-block transfer now, then enqueue its completion.
    ///
    /// Only the *completion* is deferred; the device call runs at submit time.
    /// A device error aborts fail-closed with no mutation, so no later request
    /// is issued after the first error. Fails closed on a full queue or an id
    /// already pending.
    pub fn submit_with<F>(
        &mut self,
        req: Request,
        buf: &mut [u8],
        mut exec: F,
    ) -> Result<(), BlockError>
    where
        F: FnMut(RequestOp, u64, &mut [u8]) -> Result<(), BlockError>,
    {
        if self.pending.iter().flatten().any(|c| c.id == req.id) {
            return Err(BlockError::DuplicateId);
        }
        if self.len == MAX_REQUESTS {
            return Err(BlockError::QueueFull);
        }
        exec(req.op, req.lba, buf)?;
        let tail = (self.head + self.len) % MAX_REQUESTS;
        self.pending[tail] = Some(Completion {
            id: req.id,
            op: req.op,
            lba: req.lba,
            result: Ok(()),
        });
        self.len += 1;
        self.submitted = self.submitted.saturating_add(1);
        Ok(())
    }

    fn pop(&mut self) -> Option<Completion> {
        if self.len == 0 {
            return None;
        }
        let done = self.pending[self.head].take();
        self.head = (self.head + 1) % MAX_REQUESTS;
        self.len -= 1;
        if done.is_some() {
            self.delivered = self.delivered.saturating_add(1);
        }
        done
    }

    /// Deliver exactly one queued completion (the polling path).
    #[must_use]
    pub fn poll_one(&mut self) -> Option<Completion> {
        self.pop()
    }

    /// Deliver up to `budget` queued completions, FIFO, to `deliver`.
    ///
    /// This is the explicit tick-boundary release the deferred/interrupt arm
    /// calls; it drains exactly `min(budget, pending)` entries and never more,
    /// and never advances on hidden wall-clock/elapsed time. `budget == 0`
    /// drains nothing. Returns the number drained.
    pub fn release<F>(&mut self, budget: u64, mut deliver: F) -> u64
    where
        F: FnMut(Completion),
    {
        let mut drained = 0u64;
        while drained < budget {
            match self.pop() {
                Some(done) => {
                    deliver(done);
                    drained += 1;
                }
                None => break,
            }
        }
        drained
    }
}

/// Result of a polling-vs-deferred completion-delivery comparison (S15 slice2).
///
/// Both arms issue the identical read workload (same LBA sequence and byte
/// count) over one caller-supplied accessor; only completion delivery differs.
/// The deferred arm releases at most `release_budget` completions per explicit
/// tick boundary.
///
/// **Not a performance claim.** The host has no device latency to hide, so the
/// deferred arm's overlap is simulated with the declared per-tick budget
/// `release_budget` (`K`). The only defensible claim here is queue mechanics:
/// each tick drains `min(K, pending)`, delivery is FIFO submission order, and
/// both arms issue the identical work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompletionCompare {
    /// Reads issued (same in both arms).
    pub iterations: u64,
    /// Bytes transferred (same in both arms).
    pub bytes: u64,
    /// Queue depth used to fill each arm's queue.
    pub depth: u64,
    /// Declared per-tick release budget `K` for the deferred arm.
    pub release_budget: u64,
    /// `poll_one` calls in the polling arm.
    pub polling_polls: u64,
    /// `release(K)` calls in the deferred arm (tick boundaries).
    pub deferred_releases: u64,
    /// Largest single release drain in the deferred arm (always `<= K`).
    pub deferred_max_release: u64,
}

/// Submit one batch of `batch` reads starting at workload offset `done`.
fn submit_read_batch<F>(
    queue: &mut CompletionQueue,
    start_lba: u64,
    block_count: u64,
    done: u64,
    batch: u64,
    buf: &mut [u8],
    read: &mut F,
) -> Result<(), BlockError>
where
    F: FnMut(u64, &mut [u8]) -> Result<(), BlockError>,
{
    let mut k = 0u64;
    while k < batch {
        let offset = done.checked_add(k).ok_or(BlockError::OutOfRange)?;
        let lba = start_lba
            .checked_add(offset)
            .ok_or(BlockError::OutOfRange)?
            % block_count;
        queue.submit_with(
            Request {
                id: k,
                op: RequestOp::Read,
                lba,
            },
            buf,
            |_, lba, b| read(lba, b),
        )?;
        k += 1;
    }
    Ok(())
}

/// Compare polling vs deferred completion delivery of the same read workload
/// (S15 slice2, host-verifiable queue-mechanics harness).
///
/// The polling arm submits up to `depth` reads, then drains the completion
/// queue one entry at a time with [`CompletionQueue::poll_one`]. The deferred
/// arm submits the same reads, then drains up to `release_budget` entries per
/// explicit tick boundary via [`CompletionQueue::release`].
///
/// The transfer accessor is called exactly once per read, in the same order, in
/// both arms, so both arms issue identical work; only delivery cadence differs.
/// The deferred arm makes **no throughput or latency claim** — it has no real
/// overlap on the host, only the injected budget `release_budget` (`K`).
///
/// Refusals mirror [`compare_io_schedule`]: `depth == 0` or `depth >
/// MAX_REQUESTS` returns [`BlockError::OutOfRange`] (no clamping), and
/// `release_budget == 0` is refused because it could never drain the queue.
/// The first device error aborts fail-closed (the transfer runs at submit time,
/// so no later read is issued).
#[allow(clippy::too_many_arguments)]
pub fn compare_completion_delivery<F>(
    block_size: usize,
    block_count: u64,
    start_lba: u64,
    iterations: u64,
    depth: u64,
    release_budget: u64,
    buf: &mut [u8],
    mut read: F,
) -> Result<CompletionCompare, BlockError>
where
    F: FnMut(u64, &mut [u8]) -> Result<(), BlockError>,
{
    if block_size == 0 {
        return Err(BlockError::InvalidGeometry);
    }
    if buf.len() != block_size {
        return Err(BlockError::BufferSize);
    }
    if block_count == 0 {
        return Err(BlockError::OutOfRange);
    }
    if depth == 0 || depth > MAX_REQUESTS as u64 {
        return Err(BlockError::OutOfRange);
    }
    if release_budget == 0 {
        return Err(BlockError::OutOfRange);
    }
    // Empty-load early return precedes the `start_lba` bounds check, matching
    // `compare_io_schedule` -> `bench_reads_with` exactly: with no reads issued
    // `start_lba` is never dereferenced, so an out-of-range start is accepted.
    if iterations == 0 {
        return Ok(CompletionCompare {
            iterations: 0,
            bytes: 0,
            depth,
            release_budget,
            polling_polls: 0,
            deferred_releases: 0,
            deferred_max_release: 0,
        });
    }
    if start_lba >= block_count {
        return Err(BlockError::OutOfRange);
    }

    // Polling arm: one poll per completion.
    let mut polls = 0u64;
    let mut queue = CompletionQueue::new();
    let mut done = 0u64;
    while done < iterations {
        let batch = core::cmp::min(depth, iterations - done);
        submit_read_batch(
            &mut queue,
            start_lba,
            block_count,
            done,
            batch,
            buf,
            &mut read,
        )?;
        while !queue.is_empty() {
            let completion = queue.poll_one().ok_or(BlockError::OutOfRange)?;
            completion.result?;
            polls += 1;
        }
        done += batch;
    }

    // Deferred arm: min(K, pending) per explicit tick boundary.
    let mut releases = 0u64;
    let mut max_release = 0u64;
    let mut queue = CompletionQueue::new();
    let mut done = 0u64;
    while done < iterations {
        let batch = core::cmp::min(depth, iterations - done);
        submit_read_batch(
            &mut queue,
            start_lba,
            block_count,
            done,
            batch,
            buf,
            &mut read,
        )?;
        while !queue.is_empty() {
            let drained = queue.release(release_budget, |completion| {
                debug_assert!(completion.is_ok());
            });
            releases += 1;
            max_release = core::cmp::max(max_release, drained);
        }
        done += batch;
    }

    let bytes = iterations.saturating_mul(block_size as u64);
    Ok(CompletionCompare {
        iterations,
        bytes,
        depth,
        release_budget,
        polling_polls: polls,
        deferred_releases: releases,
        deferred_max_release: max_release,
    })
}

/// A block view returned by [`DirectSource::direct_block`].
///
/// The variant is the zero-copy evidence: [`DirectView::Borrowed`] means the
/// source lent the device bytes in place and the consumer read them without a
/// copy, while [`DirectView::Copied`] means the source could not lend in place
/// and had to materialise a private copy first. [`compare_direct_io`] adds the
/// length of every `Copied` view to [`DirectIoCompare::direct_copied_bytes`], so
/// a source that copies makes the zero-copy result non-zero instead of silently
/// reporting success. That is what makes the claim falsifiable: forcing a copy
/// flips the counter.
///
/// The `Copied` variant is intentionally block-sized (the inherent cost of an
/// owned copy) and is not boxed: this `core`-only module has no allocator yet.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Copy)]
pub enum DirectView<'a> {
    /// Device bytes lent in place; the consumer borrows them with no copy.
    Borrowed(&'a [u8]),
    /// The source copied the block into this owned buffer.
    Copied([u8; BLOCK_SIZE]),
}

impl DirectView<'_> {
    /// Bytes visible to the consumer.
    fn as_slice(&self) -> &[u8] {
        match self {
            DirectView::Borrowed(bytes) => bytes,
            DirectView::Copied(bytes) => bytes,
        }
    }

    /// Bytes the source copied to produce this view (`0` when borrowed).
    fn copied_len(&self) -> usize {
        match self {
            DirectView::Borrowed(_) => 0,
            DirectView::Copied(bytes) => bytes.len(),
        }
    }
}

/// Zero-copy read source for the S15 slice3 direct-I/O harness.
///
/// Unlike [`BlockDevice::read_block`], which copies a block into a caller buffer,
/// [`Self::direct_block`] reports whether the device bytes were lent in place
/// ([`DirectView::Borrowed`]) or had to be copied ([`DirectView::Copied`]). It
/// is deliberately separate from [`BlockDevice`] so the copy-vs-direct
/// comparison can drive both arms over the *same* underlying source and prove
/// they issue identical reads.
///
/// `direct_block` must validate its own bounds and return
/// [`BlockError::OutOfRange`] rather than panicking (the [`RamDisk`] impl does).
/// The harness additionally refuses a view whose length is not the device block
/// size.
pub trait DirectSource {
    /// Block size in bytes (must be > 0 for any read to succeed).
    fn direct_block_size(&self) -> usize;

    /// Total addressable blocks.
    fn direct_block_count(&self) -> u64;

    /// Read block `lba`, reporting whether it was lent in place or copied.
    fn direct_block(&self, lba: u64) -> Result<DirectView<'_>, BlockError>;
}

impl<const BLOCKS: usize> DirectSource for RamDisk<BLOCKS> {
    fn direct_block_size(&self) -> usize {
        BLOCK_SIZE
    }

    fn direct_block_count(&self) -> u64 {
        BLOCKS as u64
    }

    fn direct_block(&self, lba: u64) -> Result<DirectView<'_>, BlockError> {
        if BLOCK_SIZE == 0 {
            return Err(BlockError::InvalidGeometry);
        }
        if lba >= self.direct_block_count() {
            return Err(BlockError::OutOfRange);
        }
        RamDisk::block(self, lba)
            .map(DirectView::Borrowed)
            .ok_or(BlockError::OutOfRange)
    }
}

/// Result of a copy-vs-direct (zero-copy) I/O comparison (S15 slice3).
///
/// Both arms issue the identical read workload (same LBA sequence, same byte
/// count) over the same [`DirectSource`]; only copy mechanics differ. Every field
/// is an exact mechanics count — no timing is measured and no speedup is claimed
/// (the host models no device latency or transfer cost).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectIoCompare {
    /// Reads issued (same in both arms).
    pub iterations: u64,
    /// Block bytes delivered (same in both arms).
    pub bytes: u64,
    /// Device block size in bytes.
    pub block_size: usize,
    /// Whole-block copies performed by the copy arm (`== iterations`).
    pub copies: u64,
    /// Bytes copied by the copy arm (`== bytes`).
    pub copied_bytes: u64,
    /// Reads served by reference in the direct arm (`== iterations`).
    pub direct_reads: u64,
    /// Bytes observed by reference in the direct arm (`== bytes`).
    pub direct_bytes: u64,
    /// Bytes the direct arm copied. `0` when every view was
    /// [`DirectView::Borrowed`]; non-zero when the source reported a copy, so
    /// a regression to "always zero" fails against a copying source.
    pub direct_copied_bytes: u64,
}

/// Workload LBA for read `offset`, wrapping within `[0, block_count)` and
/// refusing an overflowing `start_lba + offset` (no silent wrap).
fn workload_lba(start_lba: u64, offset: u64, block_count: u64) -> Result<u64, BlockError> {
    if block_count == 0 {
        return Err(BlockError::OutOfRange);
    }
    Ok(start_lba
        .checked_add(offset)
        .ok_or(BlockError::OutOfRange)?
        % block_count)
}

/// Fold `bytes` into a byte-order-sensitive 64-bit FNVa checksum.
///
/// Used by [`compare_direct_io`] to prove both arms saw the same content, not
/// just the same length. Not cryptographic; it only needs to change when any
/// observed byte changes.
fn fold_checksum(mut state: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        state ^= b as u64;
        state = state.wrapping_mul(0x0000_0100_0000_01b3);
    }
    state
}

/// FNV-1a 64-bit offset basis, the seed for [`fold_checksum`].
const CHECKSUM_SEED: u64 = 0xcbf2_9ce4_8422_2325;

/// Compare a copy-based read path against a direct-I/O / zero-copy candidate
/// over the same workload (S15 slice3, host-verifiable).
///
/// The copy arm reads each block via [`DirectSource::direct_block`] and copies
/// its bytes into `buf` (a whole-block transfer into the caller buffer). The
/// direct arm reads the same blocks in the same order and consumes each view in
/// place, copying nothing of its own — but it adds the source-reported
/// [`DirectView::Copied`] bytes to [`DirectIoCompare::direct_copied_bytes`], so
/// a source that cannot lend in place makes the direct arm's copy count
/// non-zero. Because both arms drive the same source with the same LBA sequence,
/// they issue identical reads; only the copy mechanics differ.
///
/// Both arms also fold every observed byte into a running checksum and the two
/// checksums must match. That makes the direct arm prove it consumed the same
/// *content* as the copy arm, not merely a view of the right length: a source
/// that returns correct-length garbage to the direct arm fails with
/// [`BlockError::ContentMismatch`] instead of being counted as a successful
/// zero-copy read.
///
/// Refusals mirror [`bench_reads_with`]: `block_size == 0` →
/// [`BlockError::InvalidGeometry`], `buf.len() != block_size` →
/// [`BlockError::BufferSize`], zero geometry → [`BlockError::OutOfRange`]. A
/// zero-iteration run is empty in both arms and accepts an out-of-range
/// `start_lba` (nothing is read), mirroring [`compare_io_schedule`]. The first
/// source error aborts fail-closed, so no later read is issued.
pub fn compare_direct_io<S: DirectSource>(
    source: &S,
    start_lba: u64,
    iterations: u64,
    buf: &mut [u8],
) -> Result<DirectIoCompare, BlockError> {
    let block_size = source.direct_block_size();
    if block_size == 0 {
        return Err(BlockError::InvalidGeometry);
    }
    if buf.len() != block_size {
        return Err(BlockError::BufferSize);
    }
    let block_count = source.direct_block_count();
    if block_count == 0 {
        return Err(BlockError::OutOfRange);
    }
    // Empty load precedes the start bounds check exactly as in
    // `compare_io_schedule` -> `bench_reads_with`: with no read issued
    // `start_lba` is never dereferenced, so an out-of-range start is accepted.
    if iterations == 0 {
        return Ok(DirectIoCompare {
            iterations: 0,
            bytes: 0,
            block_size,
            copies: 0,
            copied_bytes: 0,
            direct_reads: 0,
            direct_bytes: 0,
            direct_copied_bytes: 0,
        });
    }
    if start_lba >= block_count {
        return Err(BlockError::OutOfRange);
    }

    // Copy arm: device bytes -> caller buffer, one copy per block.
    let mut copy_checksum = CHECKSUM_SEED;
    let mut i = 0u64;
    while i < iterations {
        let lba = workload_lba(start_lba, i, block_count)?;
        let view = source.direct_block(lba)?;
        let block = view.as_slice();
        if block.len() != block_size {
            return Err(BlockError::BufferSize);
        }
        buf.copy_from_slice(block);
        copy_checksum = fold_checksum(copy_checksum, block);
        i += 1;
    }

    // Direct arm: the same blocks consumed in place. Any copy the *source* had
    // to perform to produce the view is reported in `direct_copied_bytes`.
    let mut direct_checksum = CHECKSUM_SEED;
    let mut direct_reads = 0u64;
    let mut direct_bytes = 0u64;
    let mut direct_copied_bytes = 0u64;
    let mut i = 0u64;
    while i < iterations {
        let lba = workload_lba(start_lba, i, block_count)?;
        let view = source.direct_block(lba)?;
        let block = view.as_slice();
        if block.len() != block_size {
            return Err(BlockError::BufferSize);
        }
        direct_reads += 1;
        direct_bytes = direct_bytes.saturating_add(block.len() as u64);
        direct_copied_bytes = direct_copied_bytes.saturating_add(view.copied_len() as u64);
        direct_checksum = fold_checksum(direct_checksum, block);
        i += 1;
    }

    // Content assertion: the direct arm must have observed exactly the bytes the
    // copy arm copied. A correct length alone is not enough.
    if direct_checksum != copy_checksum {
        return Err(BlockError::ContentMismatch);
    }

    let bytes = iterations.saturating_mul(block_size as u64);
    Ok(DirectIoCompare {
        iterations,
        bytes,
        block_size,
        copies: iterations,
        copied_bytes: bytes,
        direct_reads,
        direct_bytes,
        direct_copied_bytes,
    })
}

/// One queue depth's row in an S15 slice4 queue-depth sweep.
///
/// Every field is an exact mechanics count at that depth over the same read
/// workload: no timing is measured and no speedup is claimed. `peak_in_flight`
/// is read from the live [`RequestQueue`] rather than recomputed, so a depth
/// that failed to fill would show up as a short peak instead of being papered
/// over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DepthSweepEntry {
    /// Queue depth for this row (`1..=MAX_REQUESTS`).
    pub depth: u64,
    /// Submission batches issued (`ceil(iterations / depth)`).
    pub batches: u64,
    /// Reads in the final partial batch (`iterations % depth`; `0` = exact).
    pub tail: u64,
    /// Largest number of requests the queue held at once.
    pub peak_in_flight: u64,
    /// Reads executed (identical across every depth).
    pub reads: u64,
    /// Bytes transferred (identical across every depth).
    pub bytes: u64,
}

/// Result of a queue-depth sweep (S15 slice4).
///
/// Runs the identical read workload once per legal depth `1..=MAX_REQUESTS` and
/// reports the queue-mechanics cost of each. `entries[d]` is depth `d + 1`;
/// every depth issues the same LBA sequence and byte count, so the only thing
/// that changes across rows is how many batches the work splits into and how
/// deep the queue gets. This is a harness, not a performance claim: the host
/// models no device latency or overlap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DepthSweep {
    /// Reads issued at every depth.
    pub iterations: u64,
    /// Bytes transferred at every depth.
    pub bytes: u64,
    /// One entry per index `0..MAX_REQUESTS`, where index `d` is depth `d + 1`.
    pub entries: [DepthSweepEntry; MAX_REQUESTS],
}

/// Sweep queue depths `1..=MAX_REQUESTS` over one identical read workload
/// (S15 slice4, host-verifiable).
///
/// For each depth the harness fills a [`RequestQueue`] with up to `depth` reads,
/// drains them FIFO (each `read` performs one whole-block transfer into `buf`),
/// then repeats until `iterations` reads have run. Every depth issues the same
/// LBA sequence and byte count; only the batching changes. Because execution is
/// synchronous, reusing ids `0..batch` after a drain is legal (the previous
/// batch is fully popped first).
///
/// Refusals mirror [`bench_reads_with`]: `block_size == 0` →
/// [`BlockError::InvalidGeometry`], `buf.len() != block_size` →
/// [`BlockError::BufferSize`], zero geometry → [`BlockError::OutOfRange`]. A
/// zero-iteration run issues no read (and does not validate `start_lba`),
/// mirroring [`compare_io_schedule`]. The first device error aborts
/// fail-closed, so no later read is issued.
pub fn compare_queue_depth<F>(
    block_size: usize,
    block_count: u64,
    start_lba: u64,
    iterations: u64,
    buf: &mut [u8],
    mut read: F,
) -> Result<DepthSweep, BlockError>
where
    F: FnMut(u64, &mut [u8]) -> Result<(), BlockError>,
{
    if block_size == 0 {
        return Err(BlockError::InvalidGeometry);
    }
    if buf.len() != block_size {
        return Err(BlockError::BufferSize);
    }
    if block_count == 0 {
        return Err(BlockError::OutOfRange);
    }
    // Empty load precedes the start bounds check exactly as in
    // `compare_io_schedule`: with no read issued `start_lba` is never
    // dereferenced, so an out-of-range start is accepted.
    if iterations != 0 && start_lba >= block_count {
        return Err(BlockError::OutOfRange);
    }

    let bytes = iterations.saturating_mul(block_size as u64);
    let empty = DepthSweepEntry {
        depth: 0,
        batches: 0,
        tail: 0,
        peak_in_flight: 0,
        reads: 0,
        bytes: 0,
    };
    let mut entries = [empty; MAX_REQUESTS];

    let mut depth = 1u64;
    while depth <= MAX_REQUESTS as u64 {
        let mut queue = RequestQueue::new();
        let mut done = 0u64;
        let mut batches = 0u64;
        let mut peak_in_flight = 0u64;
        while done < iterations {
            let batch = core::cmp::min(depth, iterations - done);
            let mut k = 0u64;
            while k < batch {
                let offset = done.checked_add(k).ok_or(BlockError::OutOfRange)?;
                let lba = workload_lba(start_lba, offset, block_count)?;
                queue.submit(Request {
                    id: k,
                    op: RequestOp::Read,
                    lba,
                })?;
                k += 1;
            }
            peak_in_flight = core::cmp::max(peak_in_flight, queue.len() as u64);
            let mut drained = 0u64;
            while drained < batch {
                let completion = queue
                    .execute_next_with(buf, |_, lba, b| read(lba, b))
                    .ok_or(BlockError::OutOfRange)?;
                completion.result?;
                drained += 1;
            }
            batches += 1;
            done += batch;
        }
        entries[(depth - 1) as usize] = DepthSweepEntry {
            depth,
            batches,
            tail: iterations % depth,
            peak_in_flight,
            reads: iterations,
            bytes,
        };
        depth += 1;
    }

    Ok(DepthSweep {
        iterations,
        bytes,
        entries,
    })
}

/// Deterministic seed for the random-read LBA generator (S13 slice10). Fixed so
/// the same boot always issues the same LBA sequence, keeping the run
/// reproducible; zero is remapped by [`RandomLba::new`] because xorshift is
/// stuck at zero.
pub const RANDOM_LBA_SEED: u64 = 0x9E37_79B9_7F4A_7C15;

/// Reads in the live random-read burst (S13 slice10). Deliberately separate
/// from the sequential [`PROOF_BENCH_READS`] so the two measurements do not
/// share a code path or a gate.
pub const RANDOM_BENCH_READS: u64 = 16;

/// Deterministic pseudo-random LBA generator for the random-read bench.
///
/// xorshift64* with a fixed seed: reproducible across boots and host-testable
/// without a device. `next_below(bound)` is uniform enough for a harness
/// measurement (it is not a cryptographic RNG) and always returns a value in
/// `[0, bound)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RandomLba {
    state: u64,
}

impl RandomLba {
    /// Seed the generator. A zero seed is remapped to [`RANDOM_LBA_SEED`]
    /// because xorshift64 stays zero forever from a zero state.
    #[must_use]
    pub const fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 { RANDOM_LBA_SEED } else { seed },
        }
    }

    /// Next value in `[0, bound)`, or `None` for a zero bound (no valid LBA).
    pub fn next_below(&mut self, bound: u64) -> Option<u64> {
        if bound == 0 {
            return None;
        }
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        Some(x.wrapping_mul(0x2545_F491_4F6C_DD1D) % bound)
    }
}

/// Result of a random-read burst (S13 slice10).
///
/// Mirrors [`BenchResult`] but always carries a reduced latency population
/// (the random gate requires both an IOPS rate and per-read timing), so a
/// zero-operation run refuses instead of yielding `latency: None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RandomReadBench {
    /// Reads attempted and completed.
    pub iterations: u64,
    /// Bytes transferred (`iterations * block_size`).
    pub bytes: u64,
    /// Caller-clock units elapsed across the whole run.
    pub elapsed: u64,
    /// Number of distinct LBAs touched by the burst. A burst that aliases every
    /// read to one LBA reports `1`, so the random-I/O gate can require
    /// `distinct == iterations` and prove the LBAs were actually scattered.
    pub distinct: u64,
    /// Per-read latency reduction (never empty: a zero run refuses).
    pub latency: LatencyStats,
}

impl RandomReadBench {
    /// Operations scaled by `1_000_000` (`iterations * 1e6 / elapsed`), or `0`
    /// when `elapsed == 0` (undefined). The `1e6` scale keeps a sub-one IOPS
    /// result visible rather than truncating to zero, matching the rationale
    /// of [`BenchResult::rate_per_1000_ticks`].
    #[must_use]
    pub fn iops_per_1e6_ticks(&self) -> u64 {
        (u128::from(self.iterations) * 1_000_000)
            .checked_div(u128::from(self.elapsed))
            .unwrap_or(0) as u64
    }
}

/// Read `iterations` blocks at deterministic pseudo-random LBAs in
/// `[0, block_count)`, measuring per-read latency plus total elapsed.
///
/// `buf` must be exactly one block (`block_size` bytes). The first device error
/// aborts the run (harness integrity over partial data). Unlike
/// [`bench_reads_with`], a zero-iteration run refuses with
/// [`BlockError::EmptyRun`] because the random gate requires a latency
/// population. `seed` feeds [`RandomLba`]; the LBAs are reproducible, and the
/// returned [`RandomReadBench::distinct`] counts how many unique LBAs the burst
/// actually touched (a single-LBA alias reports `1`).
pub fn bench_random_reads_with<F, C>(
    block_size: usize,
    block_count: u64,
    iterations: u64,
    seed: u64,
    buf: &mut [u8],
    mut read: F,
    mut clock: C,
) -> Result<RandomReadBench, BlockError>
where
    F: FnMut(u64, &mut [u8]) -> Result<(), BlockError>,
    C: FnMut() -> u64,
{
    if block_size == 0 {
        return Err(BlockError::InvalidGeometry);
    }
    if buf.len() != block_size {
        return Err(BlockError::BufferSize);
    }
    if block_count == 0 {
        return Err(BlockError::OutOfRange);
    }
    if iterations == 0 {
        return Err(BlockError::EmptyRun);
    }

    let mut rng = RandomLba::new(seed);
    let mut samples = LatencySamples::new();
    let run_start = clock();
    let mut i = 0u64;
    let mut distinct = 0u64;
    while i < iterations {
        let lba = rng.next_below(block_count).ok_or(BlockError::OutOfRange)?;
        // Count this LBA only if no earlier read used it. Replay the
        // deterministic sequence from the seed so the check needs no
        // allocation (this is a `no_std` kernel path); the replay is outside
        // the per-read clock window so it cannot inflate a sample.
        let mut replay = RandomLba::new(seed);
        let mut duplicate = false;
        let mut j = 0u64;
        while j < i {
            if replay.next_below(block_count) == Some(lba) {
                duplicate = true;
                break;
            }
            j += 1;
        }
        if !duplicate {
            distinct += 1;
        }
        let op_start = clock();
        read(lba, buf)?;
        let op_end = clock();
        samples.record(op_end.saturating_sub(op_start));
        i += 1;
    }
    let elapsed = clock().saturating_sub(run_start);
    let bytes = iterations.saturating_mul(block_size as u64);
    let latency = samples.reduce().ok_or(BlockError::EmptyRun)?;

    Ok(RandomReadBench {
        iterations,
        bytes,
        elapsed,
        distinct,
        latency,
    })
}

/// Blocks on the guest-visible proof disk (S12 slice2).
pub const PROOF_BLOCKS: usize = 16;

/// Reads performed by the guest proof benchmark loop (S12 slice2).
pub const PROOF_BENCH_READS: u64 = 16;

/// Result of the guest block-device proof (S12 slice2).
///
/// The proof is deliberately end-to-end: it writes a payload and reads it
/// back, fills [`RequestQueue`] to [`MAX_REQUESTS`], proves the next submit
/// fails closed with [`BlockError::QueueFull`], drains the queue in FIFO
/// order, and then runs [`bench_reads`] over the same device with the
/// caller's clock. `ok` is true only when every step held; counts report
/// what actually succeeded so a partial device failure is visible.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockProof {
    /// Every sub-check passed.
    pub ok: bool,
    /// Successful reads (round-trip + queue drain + benchmark).
    pub reads: u64,
    /// Successful writes.
    pub writes: u64,
    /// Peak queue depth observed before the drain.
    pub depth: u64,
    /// Per-read latency reduction (`None` when the benchmark refused).
    pub latency: Option<LatencyStats>,
    /// Full benchmark result (`None` when the benchmark refused); carries
    /// bytes/ticks so the caller can report measured throughput.
    pub bench: Option<BenchResult>,
}

/// Run the guest block-device proof over `dev` (host-testable, S12 slice2).
///
/// `payload` is the one-block write pattern; `clock` is a monotonic tick
/// source (`rdtsc` in the guest, a counter on the host). Never panics: a
/// refused device call fails the proof (`ok=false`) instead of aborting.
pub fn run_block_proof<D: BlockDevice, C: FnMut() -> u64>(
    dev: &mut D,
    payload: &[u8; BLOCK_SIZE],
    clock: C,
) -> BlockProof {
    run_block_proof_with(
        dev.block_size(),
        dev.block_count(),
        payload,
        |op, lba, buf| match op {
            RequestOp::Read => dev.read_block(lba, buf),
            RequestOp::Write => dev.write_block(lba, buf),
        },
        clock,
    )
}

/// [`run_block_proof`] over a caller-supplied whole-block accessor.
///
/// The accessor form is what lets the S13 slice8 live path run the *same*
/// proof (write/read-back, queue fill + `QueueFull` refusal + FIFO drain,
/// timed bench) over the NVMe I/O queue, whose `submit` needs `&mut self` on
/// both the queue and the MMIO window. Counts are unchanged: one write,
/// `1 + MAX_REQUESTS + PROOF_BENCH_READS` reads, peak depth `MAX_REQUESTS`.
pub fn run_block_proof_with<F, C>(
    block_size: usize,
    block_count: u64,
    payload: &[u8; BLOCK_SIZE],
    mut access: F,
    mut clock: C,
) -> BlockProof
where
    F: FnMut(RequestOp, u64, &mut [u8]) -> Result<(), BlockError>,
    C: FnMut() -> u64,
{
    let mut reads = 0u64;
    let mut writes = 0u64;
    let mut ok = true;

    let mut write_buf = *payload;
    if access(RequestOp::Write, 0, &mut write_buf).is_ok() {
        writes = writes.saturating_add(1);
    } else {
        ok = false;
    }
    let mut buf = [0u8; BLOCK_SIZE];
    match access(RequestOp::Read, 0, &mut buf) {
        Ok(()) => {
            reads = reads.saturating_add(1);
            ok &= buf == *payload;
        }
        Err(_) => ok = false,
    }

    let block_count = block_count.max(1);
    let mut queue = RequestQueue::new();
    for i in 0..MAX_REQUESTS as u64 {
        // SAFETY: unreachable modulo base; `block_count` is clamped to >= 1.
        let lba = i % block_count;
        if queue
            .submit(Request {
                id: i.saturating_add(1),
                op: RequestOp::Read,
                lba,
            })
            .is_err()
        {
            ok = false;
        }
    }
    let depth = queue.len() as u64;
    ok &= depth == MAX_REQUESTS as u64;
    ok &= queue.submit(Request {
        id: MAX_REQUESTS as u64 + 1,
        op: RequestOp::Read,
        lba: 0,
    }) == Err(BlockError::QueueFull);

    for expected in 1..=MAX_REQUESTS as u64 {
        match queue.execute_next_with(&mut buf, &mut access) {
            Some(done) => {
                ok &= done.id == expected && done.is_ok();
                if done.is_ok() {
                    reads = reads.saturating_add(1);
                }
            }
            None => {
                ok = false;
                break;
            }
        }
    }
    let stats = queue.stats();
    ok &= stats.submitted == MAX_REQUESTS as u64
        && stats.completed == MAX_REQUESTS as u64
        && stats.failed == 0;

    let bench = bench_reads_with(
        block_size,
        block_count,
        0,
        PROOF_BENCH_READS,
        &mut buf,
        |lba, buf| access(RequestOp::Read, lba, buf),
        &mut clock,
    )
    .ok();
    let latency = bench.and_then(|b| b.latency);
    match latency {
        Some(lat) => reads = reads.saturating_add(lat.count as u64),
        None => ok = false,
    }

    BlockProof {
        ok,
        reads,
        writes,
        depth,
        latency,
        bench,
    }
}

/// Emit `BLOCK ok=<0|1> rd=<n> wr=<n> q=<depth>` (S12 slice2 guest proof).
pub fn write_block_line<E>(
    proof: BlockProof,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "BLOCK ok=")?;
    write_u64_dec(emit, u64::from(proof.ok))?;
    write_str(emit, " rd=")?;
    write_u64_dec(emit, proof.reads)?;
    write_str(emit, " wr=")?;
    write_u64_dec(emit, proof.writes)?;
    write_str(emit, " q=")?;
    write_u64_dec(emit, proof.depth)?;
    write_str(emit, "\n")
}

/// Emit the per-read latency line `BLOCK-LAT ok=<0|1> n=<count> min=<t>
/// med=<t> max=<t>` (S12 slice2 guest proof).
pub fn write_block_lat_line<E>(
    latency: Option<LatencyStats>,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "BLOCK-LAT ok=")?;
    match latency {
        Some(lat) => {
            write_u64_dec(emit, 1)?;
            write_str(emit, " n=")?;
            write_u64_dec(emit, lat.count as u64)?;
            write_str(emit, " min=")?;
            write_u64_dec(emit, lat.min)?;
            write_str(emit, " med=")?;
            write_u64_dec(emit, lat.median)?;
            write_str(emit, " max=")?;
            write_u64_dec(emit, lat.max)?;
        }
        None => {
            write_u64_dec(emit, 0)?;
            write_str(emit, " n=0 min=0 med=0 max=0")?;
        }
    }
    write_str(emit, "\n")
}

/// Emit the measured-throughput line `BLOCK-THRU ok=<0|1> n=<reads>
/// bytes=<n> ticks=<n> rate=<bytes-per-1000-ticks>` (S12 slice3).
///
/// `rate` is scaled by 1000 so a sub-byte-per-tick result stays visible
/// instead of truncating to zero (a raw `bytes / ticks` is `0` for the TCG
/// RAM-disk run). It is `0` when the benchmark refused or `ticks == 0`, so the
/// line never fabricates a rate.
///
/// `ok` is a work-completion proof, not a speed proof: it requires a full
/// measured run (`bytes > 0 && elapsed > 0`), NOT `rate > 0` (REVIEW #1231
/// F2). A host slow enough to truncate the rate to zero still did the reads,
/// so it keeps `ok=1` and appends ` slow=1`; the gate accepts that labelled
/// line (mirrors `NVME-RAND`/`NVME-THRU`). This avoids false-failing a valid
/// run on a ~9x slower host (REVIEW #1040). A refusal or zero-tick run has
/// `elapsed == 0`, so it still prints `ok=0`. This RAM-disk line is replaced
/// by a real device measurement in S13.
pub fn write_block_thru_line<E>(
    bench: Option<BenchResult>,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "BLOCK-THRU ok=")?;
    match bench {
        Some(b) => {
            let rate = b.rate_per_1000_ticks();
            write_u64_dec(emit, u64::from(b.bytes > 0 && b.elapsed > 0))?;
            write_str(emit, " n=")?;
            write_u64_dec(emit, b.iterations)?;
            write_str(emit, " bytes=")?;
            write_u64_dec(emit, b.bytes)?;
            write_str(emit, " ticks=")?;
            write_u64_dec(emit, b.elapsed)?;
            write_str(emit, " rate=")?;
            write_u64_dec(emit, rate)?;
            if b.bytes > 0 && b.elapsed > 0 && rate == 0 {
                write_str(emit, " slow=1")?;
            }
        }
        None => {
            write_u64_dec(emit, 0)?;
            write_str(emit, " n=0 bytes=0 ticks=0 rate=0")?;
        }
    }
    write_str(emit, "\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    use core::cell::{Cell, RefCell};

    fn req(id: u64, op: RequestOp, lba: u64) -> Request {
        Request { id, op, lba }
    }

    #[test]
    fn validate_access_rejects_bad_geometry_buffer_and_range() {
        assert_eq!(
            validate_access(0, 4, 0, 0),
            Err(BlockError::InvalidGeometry)
        );
        assert_eq!(
            validate_access(BLOCK_SIZE, 4, 0, BLOCK_SIZE - 1),
            Err(BlockError::BufferSize)
        );
        assert_eq!(
            validate_access(BLOCK_SIZE, 4, 4, BLOCK_SIZE),
            Err(BlockError::OutOfRange)
        );
        assert_eq!(validate_access(BLOCK_SIZE, 4, 3, BLOCK_SIZE), Ok(()));
    }

    #[test]
    fn ramdisk_starts_zeroed_and_reports_geometry() {
        let disk = RamDisk::<4>::new();
        assert_eq!(disk.block_size(), BLOCK_SIZE);
        assert_eq!(disk.block_count(), 4);
        let mut buf = [0xAA; BLOCK_SIZE];
        disk.read_block(0, &mut buf).unwrap();
        assert!(buf.iter().all(|&b| b == 0));
        assert!(disk.block(4).is_none());
    }

    #[test]
    fn ramdisk_write_then_read_round_trips() {
        let mut disk = RamDisk::<4>::new();
        let mut out = [0x5A; BLOCK_SIZE];
        out[0] = 1;
        out[BLOCK_SIZE - 1] = 2;
        disk.write_block(2, &out).unwrap();
        assert_eq!(disk.block(2), Some(&out[..]));

        let mut back = [0; BLOCK_SIZE];
        disk.read_block(2, &mut back).unwrap();
        assert_eq!(back, out);
        assert!(disk.block(1).unwrap().iter().all(|&b| b == 0));
    }

    #[test]
    fn ramdisk_refuses_out_of_range_without_mutation() {
        let mut disk = RamDisk::<2>::new();
        let mut buf = [0x11; BLOCK_SIZE];
        assert_eq!(disk.read_block(2, &mut buf), Err(BlockError::OutOfRange));
        assert_eq!(disk.write_block(2, &buf), Err(BlockError::OutOfRange));
        assert_eq!(
            disk.write_block(u64::MAX, &buf),
            Err(BlockError::OutOfRange)
        );
        assert!(disk.block(1).unwrap().iter().all(|&b| b == 0));
    }

    #[test]
    fn ramdisk_refuses_partial_block_transfers() {
        let mut disk = RamDisk::<2>::new();
        let mut small = [0u8; BLOCK_SIZE - 1];
        assert_eq!(disk.read_block(0, &mut small), Err(BlockError::BufferSize));
        assert_eq!(disk.write_block(0, &small), Err(BlockError::BufferSize));
    }

    #[test]
    fn queue_submit_pop_is_fifo() {
        let mut q = RequestQueue::new();
        assert!(q.is_empty());
        q.submit(req(1, RequestOp::Read, 0)).unwrap();
        q.submit(req(2, RequestOp::Write, 1)).unwrap();
        q.submit(req(3, RequestOp::Read, 2)).unwrap();
        assert_eq!(q.len(), 3);
        assert_eq!(q.pop().map(|r| r.id), Some(1));
        assert_eq!(q.pop().map(|r| r.id), Some(2));
        assert_eq!(q.pop().map(|r| r.id), Some(3));
        assert!(q.pop().is_none());
        assert!(q.is_empty());
    }

    #[test]
    fn queue_full_refuses_without_touching_pending() {
        let mut q = RequestQueue::new();
        for i in 0..MAX_REQUESTS as u64 {
            q.submit(req(i + 1, RequestOp::Read, i)).unwrap();
        }
        assert!(q.is_full());
        assert_eq!(
            q.submit(req(99, RequestOp::Read, 0)),
            Err(BlockError::QueueFull)
        );
        assert_eq!(q.len(), MAX_REQUESTS);
        assert_eq!(q.stats().submitted, MAX_REQUESTS as u64);
        let mut ids = [0u64; MAX_REQUESTS];
        for slot in &mut ids {
            *slot = q.pop().unwrap().id;
        }
        assert_eq!(ids, [1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn queue_duplicate_id_refused_even_when_space_remains() {
        let mut q = RequestQueue::new();
        q.submit(req(7, RequestOp::Read, 0)).unwrap();
        q.submit(req(8, RequestOp::Read, 1)).unwrap();
        q.pop();
        assert_eq!(
            q.submit(req(8, RequestOp::Write, 2)),
            Err(BlockError::DuplicateId)
        );
        assert_eq!(q.len(), 1);
        assert_eq!(q.stats().submitted, 2);
        // id 7 left the queue, so it may be reused.
        q.submit(req(7, RequestOp::Read, 3)).unwrap();
        assert_eq!(q.len(), 2);
    }

    #[test]
    fn execute_read_reports_data_and_stats() {
        let mut disk = RamDisk::<4>::new();
        let payload = [0xC3; BLOCK_SIZE];
        disk.write_block(1, &payload).unwrap();

        let mut q = RequestQueue::new();
        q.submit(req(10, RequestOp::Read, 1)).unwrap();
        let mut buf = [0; BLOCK_SIZE];
        let done = q.execute_next(&mut disk, &mut buf).unwrap();
        assert_eq!(
            done,
            Completion {
                id: 10,
                op: RequestOp::Read,
                lba: 1,
                result: Ok(()),
            }
        );
        assert!(done.is_ok());
        assert_eq!(buf, payload);
        assert_eq!(
            q.stats(),
            QueueStats {
                submitted: 1,
                completed: 1,
                failed: 0,
            }
        );
        assert!(q.execute_next(&mut disk, &mut buf).is_none());
    }

    #[test]
    fn execute_write_stores_data() {
        let mut disk = RamDisk::<4>::new();
        let payload = [0x7E; BLOCK_SIZE];
        let mut q = RequestQueue::new();
        q.submit(req(11, RequestOp::Write, 3)).unwrap();
        let mut buf = payload;
        let done = q.execute_next(&mut disk, &mut buf).unwrap();
        assert!(done.is_ok());
        assert_eq!(disk.block(3), Some(&payload[..]));
    }

    #[test]
    fn execute_out_of_range_reports_failure_not_silence() {
        let mut disk = RamDisk::<2>::new();
        let mut q = RequestQueue::new();
        q.submit(req(12, RequestOp::Read, 2)).unwrap();
        let mut buf = [0; BLOCK_SIZE];
        let done = q.execute_next(&mut disk, &mut buf).unwrap();
        assert_eq!(done.result, Err(BlockError::OutOfRange));
        assert_eq!(
            q.stats(),
            QueueStats {
                submitted: 1,
                completed: 1,
                failed: 1,
            }
        );
    }

    #[test]
    fn execute_next_wrong_length_buffer_reports_buffer_size() {
        let mut disk = RamDisk::<4>::new();
        let mut q = RequestQueue::new();
        q.submit(req(20, RequestOp::Read, 0)).unwrap();
        let mut small = [0u8; BLOCK_SIZE - 1];
        let done = q.execute_next(&mut disk, &mut small).unwrap();
        assert_eq!(done.result, Err(BlockError::BufferSize));
        assert!(!done.is_ok());
        assert_eq!(
            q.stats(),
            QueueStats {
                submitted: 1,
                completed: 1,
                failed: 1,
            }
        );
    }

    #[test]
    fn execute_next_empty_queue_is_none_and_leaves_stats() {
        let mut disk = RamDisk::<4>::new();
        let mut q = RequestQueue::new();
        let mut buf = [0; BLOCK_SIZE];
        assert!(q.execute_next(&mut disk, &mut buf).is_none());
        assert_eq!(
            q.stats(),
            QueueStats {
                submitted: 0,
                completed: 0,
                failed: 0,
            }
        );
        assert!(q.is_empty());
    }

    #[test]
    fn bench_reads_zero_block_device_refuses_range() {
        struct EmptyDisk;
        impl BlockDevice for EmptyDisk {
            fn block_size(&self) -> usize {
                BLOCK_SIZE
            }
            fn block_count(&self) -> u64 {
                0
            }
            fn read_block(&self, _lba: u64, _buf: &mut [u8]) -> Result<(), BlockError> {
                Ok(())
            }
            fn write_block(&mut self, _lba: u64, _buf: &[u8]) -> Result<(), BlockError> {
                Ok(())
            }
        }
        let disk = EmptyDisk;
        let mut buf = [0; BLOCK_SIZE];
        assert_eq!(
            bench_reads(&disk, 0, 1, &mut buf, || 0),
            Err(BlockError::OutOfRange)
        );
        // Zero iterations must not bypass the zero-geometry refusal (REVIEW
        // #1043 nit 1: zero geometry is a hard fault, not an empty run).
        assert_eq!(
            bench_reads(&disk, 0, 0, &mut buf, || 0),
            Err(BlockError::OutOfRange)
        );
    }

    #[test]
    fn bench_reads_counts_bytes_and_latency() {
        let disk = RamDisk::<4>::new();
        let mut buf = [0; BLOCK_SIZE];
        let mut tick = 0u64;
        let result = bench_reads(&disk, 2, 16, &mut buf, || {
            tick += 1;
            tick
        })
        .unwrap();
        assert_eq!(result.iterations, 16);
        assert_eq!(result.bytes, 16 * BLOCK_SIZE as u64);
        // 34 clock calls (one before, two per read, one after); ticks
        // increment before returning, so elapsed spans ticks 1..=34.
        assert_eq!(result.elapsed, 33);
        assert_eq!(result.bytes_per_tick, Some((16 * BLOCK_SIZE as u64) / 33));
        let lat = result.latency.unwrap();
        assert_eq!(lat.count, 16);
        assert_eq!((lat.min, lat.max), (1, 1));
        assert!(!lat.p99_valid);
    }

    #[test]
    fn bench_reads_wraps_within_device() {
        let disk = RamDisk::<2>::new();
        let mut buf = [0; BLOCK_SIZE];
        let result = bench_reads(&disk, 1, 5, &mut buf, || 0).unwrap();
        assert_eq!(result.iterations, 5);
        assert_eq!(result.elapsed, 0);
        assert_eq!(result.bytes_per_tick, None);
        assert_eq!(result.latency.unwrap().count, 5);
    }

    #[test]
    fn bench_reads_zero_iterations_is_empty_not_error() {
        let disk = RamDisk::<2>::new();
        let mut buf = [0; BLOCK_SIZE];
        let result = bench_reads(&disk, 99, 0, &mut buf, || 1).unwrap();
        assert_eq!(result.iterations, 0);
        assert_eq!(result.bytes, 0);
        assert_eq!(result.bytes_per_tick, None);
        assert!(result.latency.is_none());
    }

    #[test]
    fn bench_reads_refuses_bad_buffer_and_start() {
        let disk = RamDisk::<2>::new();
        let mut small = [0u8; BLOCK_SIZE - 1];
        assert_eq!(
            bench_reads(&disk, 0, 1, &mut small, || 0),
            Err(BlockError::BufferSize)
        );
        let mut buf = [0; BLOCK_SIZE];
        assert_eq!(
            bench_reads(&disk, 2, 1, &mut buf, || 0),
            Err(BlockError::OutOfRange)
        );
    }

    #[test]
    fn bench_reads_with_accessor_matches_device_path() {
        // S13 slice8: the accessor form must share the exact bounds and
        // timing semantics, so a live-queue caller gets no looser contract.
        let disk = RamDisk::<4>::new();
        let mut buf = [0; BLOCK_SIZE];
        let result = bench_reads_with(
            BLOCK_SIZE,
            4,
            2,
            16,
            &mut buf,
            |lba, buf| disk.read_block(lba, buf),
            || 7,
        )
        .unwrap();
        assert_eq!(result.iterations, 16);
        assert_eq!(result.bytes, 16 * BLOCK_SIZE as u64);
        assert_eq!(result.latency.unwrap().count, 16);
        // Zero geometry still refuses even with a permissive accessor.
        assert_eq!(
            bench_reads_with(BLOCK_SIZE, 0, 0, 1, &mut buf, |_, _| Ok(()), || 0),
            Err(BlockError::OutOfRange)
        );
        // A transport refusal aborts the run instead of fabricating a sample.
        assert_eq!(
            bench_reads_with(
                BLOCK_SIZE,
                4,
                0,
                1,
                &mut buf,
                |_, _| Err(BlockError::Device),
                || 0
            ),
            Err(BlockError::Device)
        );
    }

    #[test]
    fn compare_io_schedule_issues_identical_work_in_both_arms() {
        // S15 slice1: the batched arm must read the exact same LBA sequence
        // and byte count as the sequential arm; only the submission shape
        // differs.
        let mut buf = [0u8; BLOCK_SIZE];
        let mut tick = 0u64;
        let mut calls = 0usize;
        let mut lbas = [0u64; 20];
        let result = compare_io_schedule(
            BLOCK_SIZE,
            4,
            3,
            10,
            3,
            &mut buf,
            |lba, _| {
                lbas[calls] = lba;
                calls += 1;
                Ok(())
            },
            || {
                tick += 1;
                tick
            },
        )
        .unwrap();

        assert_eq!(calls, 20, "both arms read ten blocks");
        assert_eq!(&lbas[..10], &lbas[10..], "identical LBA sequence");
        assert_eq!(result.depth, 3);
        assert_eq!(result.sequential.iterations, 10);
        assert_eq!(result.batched.iterations, 10);
        assert_eq!(result.sequential.bytes, result.batched.bytes);
        assert_eq!(
            result.sequential.latency.unwrap().count,
            result.batched.latency.unwrap().count
        );
        assert_eq!(result.batched.bytes, 10 * BLOCK_SIZE as u64);
    }

    #[test]
    fn compare_io_schedule_zero_iterations_is_empty_both_arms() {
        let mut buf = [0u8; BLOCK_SIZE];
        let result =
            compare_io_schedule(BLOCK_SIZE, 4, 99, 0, 2, &mut buf, |_, _| Ok(()), || 1).unwrap();
        assert_eq!(result.sequential.iterations, 0);
        assert_eq!(result.batched.iterations, 0);
        assert!(result.batched.latency.is_none());
        assert_eq!(result.batched.bytes_per_tick, None);
    }

    #[test]
    fn compare_io_schedule_refuses_bad_depth_and_propagates_device_error() {
        let mut buf = [0u8; BLOCK_SIZE];
        let mut calls = 0u32;
        assert_eq!(
            compare_io_schedule(BLOCK_SIZE, 4, 0, 4, 0, &mut buf, |_, _| Ok(()), || 0),
            Err(BlockError::OutOfRange)
        );
        assert_eq!(
            compare_io_schedule(
                BLOCK_SIZE,
                4,
                0,
                4,
                MAX_REQUESTS as u64 + 1,
                &mut buf,
                |_, _| Ok(()),
                || 0
            ),
            Err(BlockError::OutOfRange)
        );
        assert_eq!(
            compare_io_schedule(
                BLOCK_SIZE,
                4,
                0,
                4,
                2,
                &mut buf,
                |_, _| {
                    calls += 1;
                    Err(BlockError::Device)
                },
                || 0
            ),
            Err(BlockError::Device)
        );
        assert_eq!(calls, 1, "the first device error aborts the sequential arm");
    }

    #[test]
    fn compare_io_schedule_propagates_error_during_batched_drain() {
        // REVIEW #1262 F1: the sequential arm succeeds so control reaches the
        // batched arm; the next read fails mid-drain, exercising the
        // `completion.result?` path and proving the drain stops immediately
        // instead of running the rest of the batch.
        let mut buf = [0u8; BLOCK_SIZE];
        let mut calls = 0u32;
        let iterations = 4u64;
        let result = compare_io_schedule(
            BLOCK_SIZE,
            4,
            0,
            iterations,
            2,
            &mut buf,
            |_, _| {
                calls += 1;
                if u64::from(calls) > iterations {
                    Err(BlockError::Device)
                } else {
                    Ok(())
                }
            },
            || 0,
        );
        assert_eq!(result, Err(BlockError::Device));
        assert_eq!(
            calls,
            iterations as u32 + 1,
            "batched drain stops on the first errored completion"
        );
    }

    #[test]
    fn completion_queue_release_drains_min_budget_in_fifo_order() {
        // S15 slice2: an explicit release(K) drains exactly min(K, pending)
        // completions per call, in FIFO submission order. This queue-mechanics
        // fact is the whole polling-vs-deferred claim (no timing involved).
        let mut buf = [0u8; BLOCK_SIZE];
        let mut queue = CompletionQueue::new();
        for id in 0..5u64 {
            queue
                .submit_with(req(id, RequestOp::Read, id), &mut buf, |_, _, _| Ok(()))
                .expect("queue accepts five reads");
        }
        assert_eq!(queue.pending(), 5);

        let mut delivered = [0u64; 5];
        let mut n = 0usize;
        let mut record = |c: Completion| {
            delivered[n] = c.id;
            n += 1;
        };

        assert_eq!(queue.release(2, &mut record), 2);
        assert_eq!(queue.pending(), 3);
        assert_eq!(queue.release(2, &mut record), 2);
        assert_eq!(queue.pending(), 1);
        assert_eq!(queue.release(2, &mut record), 1, "min(K, pending)");
        assert_eq!(queue.pending(), 0);
        assert_eq!(
            queue.release(2, &mut record),
            0,
            "empty release drains none"
        );
        assert_eq!(&delivered, &[0, 1, 2, 3, 4], "FIFO submission order");
        assert_eq!(queue.counts(), (5, 5));
    }

    #[test]
    fn completion_queue_poll_one_is_fifo_and_aborts_on_device_error() {
        let mut buf = [0u8; BLOCK_SIZE];
        let mut queue = CompletionQueue::new();
        queue
            .submit_with(req(7, RequestOp::Read, 0), &mut buf, |_, _, _| Ok(()))
            .expect("first read accepted");
        queue
            .submit_with(req(8, RequestOp::Read, 1), &mut buf, |_, _, _| Ok(()))
            .expect("second read accepted");
        assert_eq!(queue.poll_one().map(|c| c.id), Some(7));
        assert_eq!(queue.poll_one().map(|c| c.id), Some(8));
        assert_eq!(queue.poll_one().map(|c| c.id), None);

        // A device error at submit aborts fail-closed with no queue mutation.
        let mut calls = 0u32;
        let mut one = CompletionQueue::new();
        assert_eq!(
            one.submit_with(req(1, RequestOp::Read, 0), &mut buf, |_, _, _| {
                calls += 1;
                Err(BlockError::Device)
            }),
            Err(BlockError::Device)
        );
        assert_eq!(calls, 1, "the device call ran exactly once");
        assert!(one.is_empty(), "no completion enqueued on failure");
    }

    #[test]
    fn compare_completion_delivery_issues_identical_work_in_both_arms() {
        // Both arms must issue the exact same LBA sequence and byte count; only
        // the completion-delivery cadence differs.
        let mut buf = [0u8; BLOCK_SIZE];
        let mut calls = 0usize;
        let mut lbas = [0u64; 20];
        let result = compare_completion_delivery(
            BLOCK_SIZE,
            4,
            3,
            10,
            3,
            DEFERRED_RELEASE_BUDGET,
            &mut buf,
            |lba, _| {
                lbas[calls] = lba;
                calls += 1;
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(calls, 20, "both arms read ten blocks");
        assert_eq!(&lbas[..10], &lbas[10..], "identical LBA sequence");
        assert_eq!(result.iterations, 10);
        assert_eq!(result.bytes, 10 * BLOCK_SIZE as u64);
        assert_eq!(result.depth, 3);
        assert_eq!(result.release_budget, DEFERRED_RELEASE_BUDGET);
        assert_eq!(result.polling_polls, 10, "one poll per completion");
        // Batches 3,3,3,1 with K=2 -> ceil(3/2)*3 + ceil(1/2) = 7 releases.
        assert_eq!(result.deferred_releases, 7);
        assert_eq!(result.deferred_max_release, 2, "never exceeds K");
    }

    #[test]
    fn compare_completion_delivery_refuses_bad_depth_and_budget() {
        let mut buf = [0u8; BLOCK_SIZE];
        assert_eq!(
            compare_completion_delivery(BLOCK_SIZE, 4, 0, 4, 0, 2, &mut buf, |_, _| Ok(())),
            Err(BlockError::OutOfRange)
        );
        assert_eq!(
            compare_completion_delivery(
                BLOCK_SIZE,
                4,
                0,
                4,
                MAX_REQUESTS as u64 + 1,
                2,
                &mut buf,
                |_, _| Ok(())
            ),
            Err(BlockError::OutOfRange)
        );
        assert_eq!(
            compare_completion_delivery(BLOCK_SIZE, 4, 0, 4, 2, 0, &mut buf, |_, _| Ok(())),
            Err(BlockError::OutOfRange)
        );
    }

    #[test]
    fn compare_completion_delivery_first_device_error_aborts() {
        let mut buf = [0u8; BLOCK_SIZE];
        let mut calls = 0u32;
        let result = compare_completion_delivery(BLOCK_SIZE, 4, 0, 4, 2, 2, &mut buf, |_, _| {
            calls += 1;
            Err(BlockError::Device)
        });
        assert_eq!(result, Err(BlockError::Device));
        assert_eq!(
            calls, 1,
            "the first device error aborts before more work is issued"
        );
    }

    #[test]
    fn compare_completion_delivery_zero_iterations_is_empty() {
        // `start_lba = 99` out of a 4-block device is accepted here on purpose:
        // with zero iterations no read is issued, mirroring compare_io_schedule.
        let mut buf = [0u8; BLOCK_SIZE];
        let result =
            compare_completion_delivery(BLOCK_SIZE, 4, 99, 0, 2, 2, &mut buf, |_, _| Ok(()))
                .unwrap();
        assert_eq!(result.iterations, 0);
        assert_eq!(result.bytes, 0);
        assert_eq!(result.polling_polls, 0);
        assert_eq!(result.deferred_releases, 0);
    }

    struct RecordingSource {
        data: [[u8; BLOCK_SIZE]; 8],
        calls: core::cell::Cell<u64>,
        lbas: core::cell::RefCell<[u64; 40]>,
        fail_from: Option<u64>,
    }

    impl RecordingSource {
        fn new(fail_from: Option<u64>) -> Self {
            let mut data = [[0u8; BLOCK_SIZE]; 8];
            let mut b = 0usize;
            while b < data.len() {
                data[b][0] = b as u8;
                b += 1;
            }
            Self {
                data,
                calls: core::cell::Cell::new(0),
                lbas: core::cell::RefCell::new([0u64; 40]),
                fail_from,
            }
        }

        fn calls(&self) -> u64 {
            self.calls.get()
        }
    }

    impl DirectSource for RecordingSource {
        fn direct_block_size(&self) -> usize {
            BLOCK_SIZE
        }

        fn direct_block_count(&self) -> u64 {
            self.data.len() as u64
        }

        fn direct_block(&self, lba: u64) -> Result<DirectView<'_>, BlockError> {
            let n = self.calls.get();
            self.calls.set(n + 1);
            if let Some(fail_from) = self.fail_from {
                if n >= fail_from {
                    return Err(BlockError::Device);
                }
            }
            let idx = usize::try_from(lba).map_err(|_| BlockError::OutOfRange)?;
            let block = self.data.get(idx).ok_or(BlockError::OutOfRange)?;
            self.lbas.borrow_mut()[n as usize] = lba;
            Ok(DirectView::Borrowed(block.as_slice()))
        }
    }

    #[test]
    fn compare_direct_io_issues_identical_work_in_both_arms() {
        // S15 slice3: the direct/zero-copy arm must read the exact same LBA
        // sequence and byte count as the copy arm; only copy mechanics differ.
        let mut buf = [0u8; BLOCK_SIZE];
        let src = RecordingSource::new(None);
        let result = compare_direct_io(&src, 3, 10, &mut buf).unwrap();

        assert_eq!(src.calls(), 20, "both arms read ten blocks");
        let lbas = src.lbas.borrow();
        assert_eq!(&lbas[..10], &lbas[10..20], "identical LBA sequence");
        assert_eq!(result.iterations, 10);
        assert_eq!(result.bytes, 10 * BLOCK_SIZE as u64);
        assert_eq!(result.block_size, BLOCK_SIZE);
        assert_eq!(result.copies, 10, "one copy per block in the copy arm");
        assert_eq!(result.copied_bytes, result.bytes);
        assert_eq!(result.direct_reads, 10, "one read per block in direct arm");
        assert_eq!(result.direct_bytes, result.bytes);
        assert_eq!(
            result.direct_copied_bytes, 0,
            "a borrowing source copies nothing in the direct arm"
        );
        // The copy arm really moved the last block's bytes into `buf`
        // (start 3, ten reads over an 8-block device -> last lba 4).
        assert_eq!(buf[0], 4);
    }

    #[test]
    fn compare_direct_io_counts_copy_in_the_direct_arm() {
        // S15 closure gate: the zero-copy counter must be driven by what the
        // source reports, not by a constant. A borrowing source yields 0; the
        // same workload through a source that must copy yields `bytes`. If the
        // harness regressed to "direct_copied_bytes is always 0", this fails.
        struct CopyingSource;
        impl DirectSource for CopyingSource {
            fn direct_block_size(&self) -> usize {
                BLOCK_SIZE
            }
            fn direct_block_count(&self) -> u64 {
                8
            }
            fn direct_block(&self, lba: u64) -> Result<DirectView<'_>, BlockError> {
                if lba >= 8 {
                    return Err(BlockError::OutOfRange);
                }
                // Force a real per-block copy into an owned buffer.
                let mut owned = [lba as u8; BLOCK_SIZE];
                owned[1] = 0xA5;
                Ok(DirectView::Copied(owned))
            }
        }

        let mut buf = [0u8; BLOCK_SIZE];
        let borrowed = compare_direct_io(&RamDisk::<8>::new(), 0, 4, &mut buf).unwrap();
        assert_eq!(borrowed.direct_bytes, 4 * BLOCK_SIZE as u64);
        assert_eq!(
            borrowed.direct_copied_bytes, 0,
            "borrowing source performs no copy"
        );

        let copied = compare_direct_io(&CopyingSource, 0, 4, &mut buf).unwrap();
        assert_eq!(copied.direct_bytes, 4 * BLOCK_SIZE as u64);
        assert_eq!(
            copied.direct_copied_bytes, copied.bytes,
            "forcing a copy must flip direct_copied_bytes from 0 to bytes"
        );
        assert_ne!(
            borrowed.direct_copied_bytes, copied.direct_copied_bytes,
            "the counter distinguishes copied from borrowed reads"
        );
        // The direct arm really consumed the copied bytes.
        assert_eq!(buf[1], 0xA5);
    }

    #[test]
    fn compare_direct_io_rejects_wrong_content_in_direct_arm() {
        // Negative case for the direct-arm content check (#1281 nit 2): a source
        // that serves the real block to the copy arm but correct-length garbage
        // to the direct arm must be rejected. Length alone would let it pass.
        struct TwoFacedSource {
            calls: core::cell::Cell<u64>,
            good: [[u8; BLOCK_SIZE]; 8],
            bad: [[u8; BLOCK_SIZE]; 8],
        }
        impl TwoFacedSource {
            fn new() -> Self {
                let mut good = [[0u8; BLOCK_SIZE]; 8];
                let mut bad = [[0u8; BLOCK_SIZE]; 8];
                for (idx, (g, b)) in good.iter_mut().zip(bad.iter_mut()).enumerate() {
                    g.fill(idx as u8 + 1);
                    b.fill(0xFF);
                }
                Self {
                    calls: core::cell::Cell::new(0),
                    good,
                    bad,
                }
            }
        }
        impl DirectSource for TwoFacedSource {
            fn direct_block_size(&self) -> usize {
                BLOCK_SIZE
            }
            fn direct_block_count(&self) -> u64 {
                8
            }
            fn direct_block(&self, lba: u64) -> Result<DirectView<'_>, BlockError> {
                if lba >= 8 {
                    return Err(BlockError::OutOfRange);
                }
                let n = self.calls.get();
                self.calls.set(n + 1);
                let idx = lba as usize;
                // First `iterations` calls (4) feed the copy arm real content;
                // the following calls (the direct arm) return wrong content of
                // the same length.
                if n < 4 {
                    Ok(DirectView::Borrowed(&self.good[idx]))
                } else {
                    Ok(DirectView::Borrowed(&self.bad[idx]))
                }
            }
        }

        let mut buf = [0u8; BLOCK_SIZE];
        let src = TwoFacedSource::new();
        assert_eq!(
            compare_direct_io(&src, 0, 4, &mut buf),
            Err(BlockError::ContentMismatch),
            "the direct arm must reject correct-length but wrong-content views"
        );
        assert_eq!(src.calls.get(), 8, "both arms issued every read");
    }

    #[test]
    fn compare_direct_io_zero_iterations_is_empty() {
        // `start_lba = 99` out of an 8-block device is accepted on purpose:
        // with zero iterations no read is issued, mirroring compare_io_schedule.
        let mut buf = [0u8; BLOCK_SIZE];
        let src = RecordingSource::new(None);
        let result = compare_direct_io(&src, 99, 0, &mut buf).unwrap();
        assert_eq!(result.iterations, 0);
        assert_eq!(result.bytes, 0);
        assert_eq!(result.copies, 0);
        assert_eq!(result.direct_reads, 0);
        assert_eq!(src.calls(), 0, "no block is read");
    }

    #[test]
    fn compare_direct_io_refuses_bad_geometry_buffer_and_start() {
        struct ZeroBlocks;
        impl DirectSource for ZeroBlocks {
            fn direct_block_size(&self) -> usize {
                BLOCK_SIZE
            }
            fn direct_block_count(&self) -> u64 {
                0
            }
            fn direct_block(&self, _lba: u64) -> Result<DirectView<'_>, BlockError> {
                Ok(DirectView::Borrowed(&[]))
            }
        }
        struct ZeroBlockSize;
        impl DirectSource for ZeroBlockSize {
            fn direct_block_size(&self) -> usize {
                0
            }
            fn direct_block_count(&self) -> u64 {
                8
            }
            fn direct_block(&self, _lba: u64) -> Result<DirectView<'_>, BlockError> {
                Ok(DirectView::Borrowed(&[]))
            }
        }

        let mut short = [0u8; BLOCK_SIZE - 1];
        assert_eq!(
            compare_direct_io(&RamDisk::<4>::new(), 0, 4, &mut short),
            Err(BlockError::BufferSize)
        );
        assert_eq!(
            compare_direct_io(&RamDisk::<4>::new(), 4, 4, &mut [0u8; BLOCK_SIZE]),
            Err(BlockError::OutOfRange)
        );
        assert_eq!(
            compare_direct_io(&ZeroBlocks, 0, 0, &mut [0u8; BLOCK_SIZE]),
            Err(BlockError::OutOfRange)
        );
        assert_eq!(
            compare_direct_io(&ZeroBlockSize, 0, 1, &mut [0u8; BLOCK_SIZE]),
            Err(BlockError::InvalidGeometry)
        );
    }

    #[test]
    fn compare_direct_io_first_error_aborts_copy_arm() {
        let mut buf = [0u8; BLOCK_SIZE];
        let src = RecordingSource::new(Some(0));
        assert_eq!(
            compare_direct_io(&src, 0, 4, &mut buf),
            Err(BlockError::Device)
        );
        assert_eq!(
            src.calls(),
            1,
            "the first source error aborts before more work is issued"
        );
    }

    #[test]
    fn compare_direct_io_propagates_error_in_direct_arm() {
        // Copy arm reads four blocks (calls 0..4); the direct arm's first call
        // (n == 4) fails, proving the direct arm aborts on its first error too.
        let mut buf = [0u8; BLOCK_SIZE];
        let src = RecordingSource::new(Some(4));
        assert_eq!(
            compare_direct_io(&src, 0, 4, &mut buf),
            Err(BlockError::Device)
        );
        assert_eq!(src.calls(), 5, "direct arm stops on its first error");
    }

    #[test]
    fn compare_queue_depth_sweep_reports_batches_and_peak() {
        // S15 slice4: every depth reads the same workload; only the batch split
        // and the observed queue fill change. `peak_in_flight` comes from the
        // live queue, so a depth that failed to fill would fail this assertion.
        let mut buf = [0u8; BLOCK_SIZE];
        let iterations = 10u64;
        let result =
            compare_queue_depth(BLOCK_SIZE, 4, 3, iterations, &mut buf, |_, _| Ok(())).unwrap();

        assert_eq!(result.iterations, iterations);
        assert_eq!(result.bytes, iterations * BLOCK_SIZE as u64);
        for (i, entry) in result.entries.iter().enumerate() {
            let depth = i as u64 + 1;
            assert_eq!(entry.depth, depth);
            assert_eq!(
                entry.peak_in_flight,
                core::cmp::min(depth, iterations),
                "depth {depth} fills to min(depth, iterations)"
            );
            assert_eq!(entry.batches, iterations.div_ceil(depth));
            assert_eq!(entry.tail, iterations % depth);
            assert_eq!(entry.reads, iterations);
            assert_eq!(entry.bytes, result.bytes);
        }
    }

    #[test]
    fn compare_queue_depth_issues_identical_lbas_at_every_depth() {
        // Same LBA sequence at every depth: batching must not change the work.
        let mut buf = [0u8; BLOCK_SIZE];
        let iterations = 10usize;
        let mut lbas = [0u64; 10 * MAX_REQUESTS];
        let mut calls = 0usize;
        compare_queue_depth(BLOCK_SIZE, 4, 3, iterations as u64, &mut buf, |lba, _| {
            lbas[calls] = lba;
            calls += 1;
            Ok(())
        })
        .unwrap();

        assert_eq!(calls, iterations * MAX_REQUESTS);
        let first = &lbas[..iterations];
        for row in 0..MAX_REQUESTS {
            assert_eq!(
                &lbas[row * iterations..(row + 1) * iterations],
                first,
                "depth {} issues the same LBA sequence",
                row + 1
            );
        }
    }

    #[test]
    fn compare_queue_depth_zero_iterations_is_empty_and_skips_start_check() {
        // `start_lba = 99` on a 4-block device is accepted: an empty load reads
        // nothing, mirroring compare_io_schedule.
        let mut buf = [0u8; BLOCK_SIZE];
        let mut calls = 0u32;
        let result = compare_queue_depth(BLOCK_SIZE, 4, 99, 0, &mut buf, |_, _| {
            calls += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(calls, 0);
        assert_eq!(result.iterations, 0);
        assert_eq!(result.bytes, 0);
        for (i, entry) in result.entries.iter().enumerate() {
            assert_eq!(entry.depth, i as u64 + 1);
            assert_eq!(entry.reads, 0);
            assert_eq!(entry.batches, 0);
            assert_eq!(entry.peak_in_flight, 0);
        }
    }

    #[test]
    fn compare_queue_depth_refuses_bad_geometry_buffer_and_start() {
        let mut short = [0u8; BLOCK_SIZE - 1];
        assert_eq!(
            compare_queue_depth(0, 4, 0, 1, &mut [0u8; BLOCK_SIZE], |_, _| Ok(())),
            Err(BlockError::InvalidGeometry)
        );
        assert_eq!(
            compare_queue_depth(BLOCK_SIZE, 4, 0, 1, &mut short, |_, _| Ok(())),
            Err(BlockError::BufferSize)
        );
        assert_eq!(
            compare_queue_depth(BLOCK_SIZE, 0, 0, 1, &mut [0u8; BLOCK_SIZE], |_, _| Ok(())),
            Err(BlockError::OutOfRange)
        );
        assert_eq!(
            compare_queue_depth(BLOCK_SIZE, 4, 4, 1, &mut [0u8; BLOCK_SIZE], |_, _| Ok(())),
            Err(BlockError::OutOfRange)
        );
    }

    #[test]
    fn compare_queue_depth_first_error_aborts_sweep() {
        let mut buf = [0u8; BLOCK_SIZE];
        let mut calls = 0u32;
        assert_eq!(
            compare_queue_depth(BLOCK_SIZE, 4, 0, 4, &mut buf, |_, _| {
                calls += 1;
                Err(BlockError::Device)
            }),
            Err(BlockError::Device)
        );
        assert_eq!(calls, 1, "the first device error aborts before more work");
    }

    #[test]
    fn execute_next_with_uses_accessor_and_accounts_failures() {
        let mut disk = RamDisk::<2>::new();
        let mut buf = [0; BLOCK_SIZE];
        let mut queue = RequestQueue::new();
        queue
            .submit(req(1, RequestOp::Read, 0))
            .expect("queue accepts first read");
        let done = queue
            .execute_next_with(&mut buf, |op, lba, buf| match op {
                RequestOp::Read => disk.read_block(lba, buf),
                RequestOp::Write => disk.write_block(lba, buf),
            })
            .expect("one completion");
        assert!(done.is_ok());
        assert_eq!(done.id, 1);

        queue
            .submit(req(2, RequestOp::Write, 0))
            .expect("queue accepts write");
        let done = queue
            .execute_next_with(&mut buf, |_, _, _| Err(BlockError::Device))
            .expect("refused transfer is still a completion");
        assert_eq!(done.result, Err(BlockError::Device));
        let stats = queue.stats();
        assert_eq!(stats.completed, 2);
        assert_eq!(stats.failed, 1);
    }

    #[test]
    fn block_proof_with_accessor_matches_device_counts() {
        // S13 slice8: the live path runs this exact proof over its I/O queue,
        // so the accessor form must produce the same ok/counts/depth as the
        // BlockDevice form.
        let mut disk = RamDisk::<PROOF_BLOCKS>::new();
        let payload = [0xA7; BLOCK_SIZE];
        let proof = run_block_proof_with(
            disk.block_size(),
            disk.block_count(),
            &payload,
            |op, lba, buf| match op {
                RequestOp::Read => disk.read_block(lba, buf),
                RequestOp::Write => disk.write_block(lba, buf),
            },
            || 0,
        );
        assert!(proof.ok, "accessor proof must pass: {proof:?}");
        assert_eq!(proof.reads, 1 + MAX_REQUESTS as u64 + PROOF_BENCH_READS);
        assert_eq!(proof.writes, 1);
        assert_eq!(proof.depth, MAX_REQUESTS as u64);
        assert_eq!(disk.block(0), Some(&payload[..]));
    }

    #[test]
    fn block_proof_with_fails_closed_on_transport_refusal() {
        let payload = [0x5A; BLOCK_SIZE];
        let proof = run_block_proof_with(
            BLOCK_SIZE,
            4,
            &payload,
            |_, _, _| Err(BlockError::Device),
            || 0,
        );
        assert!(!proof.ok);
        assert_eq!(proof.writes, 0);
        assert_eq!(proof.reads, 0);
        assert_eq!(proof.depth, MAX_REQUESTS as u64);
        assert!(proof.latency.is_none());
    }

    #[test]
    fn block_proof_passes_on_ramdisk_with_full_queue() {
        let mut disk = RamDisk::<PROOF_BLOCKS>::new();
        let payload = [0xA7; BLOCK_SIZE];
        let sentinel = [0x3C; BLOCK_SIZE];
        disk.write_block(1, &sentinel).unwrap();
        let mut tick = 0u64;
        let proof = run_block_proof(&mut disk, &payload, || {
            tick += 1;
            tick
        });
        assert!(proof.ok, "proof must pass: {proof:?}");
        // 1 round-trip read + MAX_REQUESTS queue reads + PROOF_BENCH_READS.
        assert_eq!(proof.reads, 1 + MAX_REQUESTS as u64 + PROOF_BENCH_READS);
        assert_eq!(proof.writes, 1);
        assert_eq!(proof.depth, MAX_REQUESTS as u64);
        let lat = proof.latency.unwrap();
        assert_eq!(lat.count as u64, PROOF_BENCH_READS);
        let bench = proof.bench.unwrap();
        assert_eq!(bench.iterations, PROOF_BENCH_READS);
        assert_eq!(bench.bytes, PROOF_BENCH_READS * BLOCK_SIZE as u64);
        assert!(bench.bytes_per_tick.is_some());
        // The write targeted lba 0: block 0 holds the payload and the
        // pre-filled neighbour block 1 is byte-for-byte unchanged.
        assert_eq!(disk.block(0), Some(&payload[..]));
        assert_eq!(disk.block(1), Some(&sentinel[..]));
    }

    struct WriteFailDisk;

    impl BlockDevice for WriteFailDisk {
        fn block_size(&self) -> usize {
            BLOCK_SIZE
        }
        fn block_count(&self) -> u64 {
            1
        }
        fn read_block(&self, _lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
            buf.fill(0);
            Ok(())
        }
        fn write_block(&mut self, _lba: u64, _buf: &[u8]) -> Result<(), BlockError> {
            Err(BlockError::OutOfRange)
        }
    }

    #[test]
    fn block_proof_fails_closed_on_write_refusal() {
        let mut disk = WriteFailDisk;
        let payload = [0x5A; BLOCK_SIZE];
        let proof = run_block_proof(&mut disk, &payload, || 0);
        assert!(!proof.ok);
        assert_eq!(proof.writes, 0);
        // The zero-filled read-back counts as a device read but cannot equal
        // the payload, so `ok` still fails closed.
        assert_eq!(proof.reads, 1 + MAX_REQUESTS as u64 + PROOF_BENCH_READS);
        assert_eq!(proof.depth, MAX_REQUESTS as u64);
        assert!(proof.latency.is_some());
    }

    struct ReadFailDisk;

    impl BlockDevice for ReadFailDisk {
        fn block_size(&self) -> usize {
            BLOCK_SIZE
        }
        fn block_count(&self) -> u64 {
            1
        }
        fn read_block(&self, _lba: u64, _buf: &mut [u8]) -> Result<(), BlockError> {
            Err(BlockError::OutOfRange)
        }
        fn write_block(&mut self, _lba: u64, _buf: &[u8]) -> Result<(), BlockError> {
            Ok(())
        }
    }

    #[test]
    fn block_proof_fails_closed_on_read_refusal() {
        let mut disk = ReadFailDisk;
        let payload = [0x5A; BLOCK_SIZE];
        let proof = run_block_proof(&mut disk, &payload, || 0);
        assert!(!proof.ok);
        assert_eq!(proof.writes, 1);
        assert_eq!(proof.reads, 0);
        assert_eq!(proof.depth, MAX_REQUESTS as u64);
        assert!(proof.latency.is_none());
        assert!(proof.bench.is_none());
    }

    struct FailAfterDisk {
        reads: Cell<usize>,
        fail_after: usize,
        data: RefCell<[u8; BLOCK_SIZE]>,
    }

    impl FailAfterDisk {
        fn new(fail_after: usize) -> Self {
            Self {
                reads: Cell::new(0),
                fail_after,
                data: RefCell::new([0; BLOCK_SIZE]),
            }
        }
    }

    impl BlockDevice for FailAfterDisk {
        fn block_size(&self) -> usize {
            BLOCK_SIZE
        }
        fn block_count(&self) -> u64 {
            1
        }
        fn read_block(&self, _lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
            let seen = self.reads.get();
            self.reads.set(seen + 1);
            if seen >= self.fail_after {
                return Err(BlockError::OutOfRange);
            }
            buf.copy_from_slice(&self.data.borrow()[..]);
            Ok(())
        }
        fn write_block(&mut self, _lba: u64, buf: &[u8]) -> Result<(), BlockError> {
            self.data.borrow_mut().copy_from_slice(buf);
            Ok(())
        }
    }

    #[test]
    fn block_proof_fails_closed_mid_drain_after_read_fault() {
        // The round-trip read (read #0) succeeds; the first queue-drain read
        // (read #1) fails, exercising the `done.is_ok() == false` drain branch,
        // the `stats.failed > 0` settle, and the bench refusal (REVIEW #1039).
        let mut disk = FailAfterDisk::new(1);
        let payload = [0x6B; BLOCK_SIZE];
        let proof = run_block_proof(&mut disk, &payload, || 0);
        assert!(!proof.ok);
        assert_eq!(proof.writes, 1);
        assert_eq!(proof.reads, 1);
        assert_eq!(proof.depth, MAX_REQUESTS as u64);
        assert!(proof.latency.is_none());
        assert!(proof.bench.is_none());
    }

    #[test]
    fn block_line_shape_is_pinned() {
        let mut out = Vec::new();
        write_block_line(
            BlockProof {
                ok: true,
                reads: 25,
                writes: 1,
                depth: 8,
                latency: None,
                bench: None,
            },
            &mut |b| -> Result<(), ()> {
                out.push(b);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "BLOCK ok=1 rd=25 wr=1 q=8\n"
        );

        let mut out = Vec::new();
        write_block_line(
            BlockProof {
                ok: false,
                reads: 0,
                writes: 0,
                depth: 0,
                latency: None,
                bench: None,
            },
            &mut |b| -> Result<(), ()> {
                out.push(b);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "BLOCK ok=0 rd=0 wr=0 q=0\n"
        );
    }

    #[test]
    fn block_lat_line_shape_is_pinned() {
        let mut out = Vec::new();
        write_block_lat_line(
            Some(LatencyStats {
                count: 16,
                dropped: 0,
                min: 120,
                median: 140,
                p99: 180,
                max: 200,
                p99_valid: false,
            }),
            &mut |b| -> Result<(), ()> {
                out.push(b);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "BLOCK-LAT ok=1 n=16 min=120 med=140 max=200\n"
        );

        let mut out = Vec::new();
        write_block_lat_line(None, &mut |b| -> Result<(), ()> {
            out.push(b);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "BLOCK-LAT ok=0 n=0 min=0 med=0 max=0\n"
        );
    }

    #[test]
    fn block_thru_line_shape_is_pinned() {
        let mut out = Vec::new();
        write_block_thru_line(
            Some(BenchResult {
                iterations: 16,
                bytes: 16 * BLOCK_SIZE as u64,
                elapsed: 100,
                bytes_per_tick: Some(81),
                latency: None,
            }),
            &mut |b| -> Result<(), ()> {
                out.push(b);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "BLOCK-THRU ok=1 n=16 bytes=8192 ticks=100 rate=81920\n"
        );

        let mut out = Vec::new();
        write_block_thru_line(
            Some(BenchResult {
                iterations: 16,
                bytes: 16 * BLOCK_SIZE as u64,
                elapsed: 0,
                bytes_per_tick: None,
                latency: None,
            }),
            &mut |b| -> Result<(), ()> {
                out.push(b);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "BLOCK-THRU ok=0 n=16 bytes=8192 ticks=0 rate=0\n"
        );

        // A measured run slower than `bytes * 1000` ticks truncates the rate to
        // zero; the work still completed, so `ok=1` and the line carries
        // `slow=1` so this is distinguishable from a refusal (REVIEW #1231 F2).
        let mut out = Vec::new();
        write_block_thru_line(
            Some(BenchResult {
                iterations: 16,
                bytes: 16 * BLOCK_SIZE as u64,
                elapsed: 20_000_000,
                bytes_per_tick: Some(0),
                latency: None,
            }),
            &mut |b| -> Result<(), ()> {
                out.push(b);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "BLOCK-THRU ok=1 n=16 bytes=8192 ticks=20000000 rate=0 slow=1\n"
        );

        let mut out = Vec::new();
        write_block_thru_line(None, &mut |b| -> Result<(), ()> {
            out.push(b);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "BLOCK-THRU ok=0 n=0 bytes=0 ticks=0 rate=0\n"
        );
    }

    #[test]
    fn random_lba_is_deterministic_and_bounded() {
        let mut a = RandomLba::new(RANDOM_LBA_SEED);
        let mut b = RandomLba::new(RANDOM_LBA_SEED);
        let mut distinct = [false; 8];
        for _ in 0..64 {
            let x = a.next_below(8).unwrap();
            let y = b.next_below(8).unwrap();
            assert_eq!(x, y, "same seed must replay the same LBA sequence");
            assert!(x < 8, "LBA must stay inside [0, bound)");
            distinct[x as usize] = true;
        }
        assert!(
            distinct.iter().filter(|&&hit| hit).count() > 1,
            "the generator must not degenerate to a fixed LBA"
        );
    }

    #[test]
    fn random_lba_zero_bound_and_zero_seed_fail_closed() {
        let mut rng = RandomLba::new(RANDOM_LBA_SEED);
        assert_eq!(rng.next_below(0), None);
        // A zero seed is remapped so xorshift cannot stay stuck at zero.
        let mut zero = RandomLba::new(0);
        let mut nonzero = RandomLba::new(RANDOM_LBA_SEED);
        assert_eq!(zero.next_below(u64::MAX), nonzero.next_below(u64::MAX));
    }

    #[test]
    fn random_lba_different_seeds_diverge() {
        let mut a = RandomLba::new(0x1234_5678_9ABC_DEF0);
        let mut b = RandomLba::new(0x0FED_CBA9_8765_4321);
        let mut diverged = false;
        for _ in 0..16 {
            if a.next_below(1024) != b.next_below(1024) {
                diverged = true;
            }
        }
        assert!(diverged, "different seeds must produce different LBAs");
    }

    #[test]
    fn bench_random_reads_counts_bytes_latency_and_distinct_lbas() {
        let mut buf = [0u8; BLOCK_SIZE];
        let mut tick = 0u64;
        let mut seen = Vec::new();
        let result = bench_random_reads_with(
            BLOCK_SIZE,
            2048,
            16,
            RANDOM_LBA_SEED,
            &mut buf,
            |lba, out| {
                assert_eq!(out.len(), BLOCK_SIZE);
                seen.push(lba);
                Ok(())
            },
            || {
                tick += 7;
                tick
            },
        )
        .unwrap();
        assert_eq!(result.iterations, 16);
        assert_eq!(result.bytes, 16 * BLOCK_SIZE as u64);
        assert_eq!(result.latency.count, 16);
        assert!(result.elapsed > 0);
        assert_eq!(result.iops_per_1e6_ticks(), 16 * 1_000_000 / result.elapsed);
        assert_eq!(
            result.distinct, 16,
            "the seeded burst over 2048 blocks must touch 16 distinct LBAs"
        );
        let mut unique = seen.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(
            unique.len() as u64,
            result.distinct,
            "reported distinct must match the actual unique LBA count"
        );
    }

    #[test]
    fn bench_random_reads_reports_distinct_one_when_lbas_alias() {
        // A one-block device forces every read onto LBA 0: the burst still
        // completes, but `distinct` must report the alias instead of claiming a
        // scatter. This is the negative the random-I/O gate has to reject.
        let mut buf = [0u8; BLOCK_SIZE];
        let clock = || 1u64;
        let result = bench_random_reads_with(
            BLOCK_SIZE,
            1,
            16,
            RANDOM_LBA_SEED,
            &mut buf,
            |_, _| Ok(()),
            clock,
        )
        .unwrap();
        assert_eq!(result.iterations, 16);
        assert_eq!(result.distinct, 1, "all reads alias to one LBA");
    }

    #[test]
    fn bench_random_reads_refuses_empty_and_bad_geometry() {
        let mut buf = [0u8; BLOCK_SIZE];
        let clock = || 0u64;
        assert_eq!(
            bench_random_reads_with(BLOCK_SIZE, 0, 16, 1, &mut buf, |_, _| Ok(()), clock),
            Err(BlockError::OutOfRange)
        );
        assert_eq!(
            bench_random_reads_with(0, 16, 16, 1, &mut buf, |_, _| Ok(()), clock),
            Err(BlockError::InvalidGeometry)
        );
        let mut small = [0u8; 1];
        assert_eq!(
            bench_random_reads_with(BLOCK_SIZE, 16, 16, 1, &mut small, |_, _| Ok(()), clock),
            Err(BlockError::BufferSize)
        );
        assert_eq!(
            bench_random_reads_with(BLOCK_SIZE, 16, 0, 1, &mut buf, |_, _| Ok(()), clock),
            Err(BlockError::EmptyRun)
        );
    }

    #[test]
    fn bench_random_reads_aborts_on_first_device_error() {
        let mut buf = [0u8; BLOCK_SIZE];
        let mut calls = 0u32;
        let result = bench_random_reads_with(
            BLOCK_SIZE,
            16,
            16,
            RANDOM_LBA_SEED,
            &mut buf,
            |_, _| {
                calls += 1;
                Err(BlockError::Device)
            },
            || 1,
        );
        assert_eq!(result, Err(BlockError::Device));
        assert_eq!(calls, 1, "the first device error must abort the run");
    }

    #[test]
    fn random_bench_zero_ticks_has_no_invented_rate() {
        let bench = RandomReadBench {
            iterations: 16,
            bytes: 8192,
            elapsed: 0,
            distinct: 16,
            latency: LatencyStats {
                count: 16,
                dropped: 0,
                min: 1,
                median: 1,
                p99: 1,
                max: 1,
                p99_valid: false,
            },
        };
        assert_eq!(bench.iops_per_1e6_ticks(), 0);
    }
}
