//! S11 slice 1/2/3 — syscall ABI skeleton (host-testable, no live gate wired).
//!
//! This slice defines the wire contract the future live entry stub will
//! consume, so the ABI shape is pinned on the host before any `int`/`syscall`
//! gate is installed:
//!
//! - `rax` carries the call number ([`SyscallNumber`]), `rdi`/`rsi`/`rdx`
//!   carry arguments 0-2 ([`RawSyscall`]).
//! - Success is a non-negative `u64`; failure is a stable negative
//!   [`SyscallError`] code (never a panic, never a torn success).
//! - Unknown numbers, bad user ranges, and a missing kernel current process
//!   fail closed without delivering anything.
//!
//! Slice 1 wires three calls end-to-end through the real [`ProcessTable`]:
//!
//! - [`SyscallNumber::AbiVersion`] — `rax = 1`, returns [`SYSCALL_ABI_VERSION`]
//!   so userspace can negotiate before using any other call.
//! - [`SyscallNumber::GetPid`] — returns the kernel-bound current pid, never a
//!   caller-supplied value. A terminated in-place record is refused.
//! - [`SyscallNumber::Send`] — `(to, buf, len)`; the sender is always the
//!   kernel current process (`ProcessTable::send_current`), so CPL3 cannot
//!   forge an origin. The payload is copied in through [`UserMemory`] only
//!   after the range validates; a refused copy leaves the mailbox untouched.
//!
//! Slice 2 adds the fail-closed receive and exit:
//!
//! - [`SyscallNumber::Recv`] — `(buf, cap)`; the message is copied out
//!   through [`UserMemory::write`] and popped **only** after a full copy. A
//!   too-small or faulting destination leaves the message queued and returns
//!   a stable error, so no delivery is ever silently lost.
//! - [`SyscallNumber::Exit`] — terminates the kernel-bound current process
//!   (there is no user pid argument), so CPL3 cannot exit another process.
//!
//! Slice 3 models the live entry on the host before any ring-3 gate is
//! installed: [`enter`] derives a per-call [`CurrentAddressSpace`] from the
//! kernel current record (never a pid/root argument), opens [`UserMemory`] for
//! that root, and turns a successful `Exit` into [`EntryOutcome::SwitchAway`]
//! so the stub cannot resume a destroyed process. The live `int`/`syscall`
//! gate is installed, but it still opens a refusing memory backend: slice 4
//! (below) lands and host-pins that backend, and the next slice wires it into
//! the live entry. Only the `open` callback changes, not the dispatch shape
//! pinned here.
//!
//! Slice 3b closes the preemption window REVIEW #934(a): [`enter`] now takes a
//! [`IrqGuard`], held across the snapshot → open → [`dispatch`] span. An
//! interrupt gate clears IF on entry, so a timer tick cannot rebind the kernel
//! current process between the address-space snapshot and delivery (which
//! would copy for one root and route/deliver for another). The reference is a
//! **call-site convention**, not proof that IF is currently 0: the token is
//! `Copy` and [`crate::cpu::sti`] is a free function, so a caller can
//! `cli → enter → sti` and still pass `&guard`. Correctness relies on no
//! `sti` (and no guard drop) while a guard is alive. It does mirror
//! `Scheduler::dispatch_gated` in making an *ungated* call site a compile
//! error.
//!
//! On [`EntryOutcome::SwitchAway`] the real `CR3` switch happens **after**
//! `enter` returns. The active page-table root is the frame currently loaded
//! in `CR3`, so #58(b) keeps it out of the `release` callback: `enter` hands it
//! back in [`DeferredExit`] and the stub frees it only after loading the next
//! address space. The caller must keep this guard alive across that whole
//! switch-away: dropping it first re-opens the tick window where
//! `current`/`CR3` can be rebound, so the stub would switch to a stale target
//! or free a root still in `CR3`.
//!
//! Slice 3f closes #58(c): a release refused during the `Exit` drain is no
//! longer folded into a silent success. [`DeferredExit::finish`] is the single
//! post-switch cleanup call: it consumes the payload, frees the withheld root,
//! and returns [`CleanupIncomplete`] if the drain leaked or that free was
//! refused. The `Result` is `#[must_use]`, so a stub cannot ignore an incomplete
//! shutdown and claim a clean exit (REVIEW #950) — it must idle/hlt instead.
//!
//! Slice 3u lands the real page-table user-copy backend on the host:
//! [`copy_from_user`] / [`copy_to_user`] walk the live root page by page,
//! requiring `PRESENT | USER` (plus `WRITABLE` for copy-out) on **every**
//! entry of the chain via [`walk_full_user_flags`], matching the MMU's
//! all-level rule, and translating through the supplied physical lookup.
//!
//! Slice 3v wires the guest backend ([`GuestUserMemory`], guest-only) into the
//! live `int 0x80` entry's `open` callback: the same walk translates each page
//! through the identity-mapped physical tables, and the copy lands in
//! identity-mapped RAM. Host builds keep the refusing backend; the live proof
//! is a CPL3 program that issues `Send` and `Recv` through `int 0x80`.

use crate::cpu::IrqGuard;
use crate::page_table::{walk_full_user_flags, PageFlags, PAGE_OFFSET_MASK, PAGE_SIZE};
use crate::process::{
    IpcError, ProcessError, ProcessState, ProcessTable, RecvError, Resource, ResourceKind,
    MAX_MESSAGE_BYTES,
};

/// First published syscall ABI version. Increment on any breaking wire change.
pub const SYSCALL_ABI_VERSION: u64 = 1;

/// Argument slots carried by [`RawSyscall`] (`rdi`, `rsi`, `rdx`).
pub const MAX_SYSCALL_ARGS: usize = 3;

/// Top of the canonical lower (user) address half: `0x0000_8000_0000_0000`.
/// A user range must stay strictly below this and may not wrap.
pub const USER_ADDRESS_TOP: u64 = 0x0000_8000_0000_0000;

/// Stable syscall numbers. Never renumber a published value; bump the ABI
/// version for a breaking change instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum SyscallNumber {
    /// Return [`SYSCALL_ABI_VERSION`] (no arguments).
    AbiVersion = 1,
    /// Return the kernel-bound current pid (no arguments).
    GetPid = 2,
    /// `args = [to, buf, len]`: copy `buf[..len]` from the current process.
    Send = 3,
    /// `args = [buf, cap]`: copy the oldest message for the current process
    /// into `buf`, popping it only when the copy fully succeeds. Returns the
    /// delivered byte count.
    Recv = 4,
    /// Terminate the kernel-bound current process (no arguments).
    ///
    /// `dispatch` reports `Ok(0)` so the wire value is uniform, but a live
    /// entry stub must treat success as [`EntryOutcome::SwitchAway`]: `Exit`
    /// never returns to the caller it destroyed, so the stub must switch away
    /// and must never `iret` to that process's frame.
    Exit = 5,
}

impl SyscallNumber {
    /// Decode a raw `rax` number, refusing anything unpublished.
    pub const fn from_raw(raw: u64) -> Option<Self> {
        match raw {
            1 => Some(Self::AbiVersion),
            2 => Some(Self::GetPid),
            3 => Some(Self::Send),
            4 => Some(Self::Recv),
            5 => Some(Self::Exit),
            _ => None,
        }
    }

    /// Wire value for this call.
    pub const fn raw(self) -> u64 {
        self as u64
    }
}

/// Stable failure codes returned in `rax` (success is `>= 0`).
///
/// The numeric values are part of the ABI: append new variants, never
/// renumber. Every code is negative so userspace can branch on the sign
/// before decoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i64)]
pub enum SyscallError {
    /// `rax` does not name a published [`SyscallNumber`].
    UnknownSyscall = -1,
    /// The user buffer is null, outside the user half, or wraps.
    BadUserBuffer = -2,
    /// No process is bound as the kernel current process.
    NoCurrentProcess = -3,
    /// Destination pid is not in the process table.
    UnknownPid = -4,
    /// A process cannot send to itself.
    SelfSend = -5,
    /// The receiver mailbox already holds [`crate::process::MAX_MESSAGES`].
    MailboxFull = -6,
    /// Payload is longer than [`MAX_MESSAGE_BYTES`].
    MessageTooLarge = -7,
    /// The current process is terminated.
    SenderTerminated = -8,
    /// The destination process is terminated.
    ReceiverTerminated = -9,
    /// The current process has no queued message.
    MailboxEmpty = -10,
    /// The receive destination was smaller than the queued message (the
    /// message is retained).
    BufferTooSmall = -11,
    /// The current process could not be terminated by `Exit`.
    ExitFailed = -12,
    /// The current process owns no address-space root, so a copy-in/out call
    /// cannot open its memory. Fail closed rather than fall back to kernel
    /// memory.
    AddressSpaceMissing = -13,
}

impl SyscallError {
    /// Wire value as the signed `rax` return code.
    pub const fn code(self) -> i64 {
        self as i64
    }

    /// Map a kernel IPC refusal to its stable ABI code. Exhaustive so a new
    /// [`IpcError`] cannot silently fall through to a wrong code.
    pub const fn from_ipc(error: IpcError) -> Self {
        match error {
            IpcError::UnknownPid => Self::UnknownPid,
            IpcError::NoCurrentProcess => Self::NoCurrentProcess,
            IpcError::SenderTerminated => Self::SenderTerminated,
            IpcError::ReceiverTerminated => Self::ReceiverTerminated,
            IpcError::SelfSend => Self::SelfSend,
            IpcError::MailboxFull => Self::MailboxFull,
            IpcError::MailboxEmpty => Self::MailboxEmpty,
            IpcError::MessageTooLarge => Self::MessageTooLarge,
        }
    }
}

/// Raw call as it arrives from the entry stub: number plus `rdi`/`rsi`/`rdx`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawSyscall {
    /// `rax` value; decoded through [`SyscallNumber::from_raw`].
    pub number: u64,
    /// `rdi`, `rsi`, `rdx` in that order; ignored by argument-free calls.
    pub args: [u64; MAX_SYSCALL_ARGS],
}

impl RawSyscall {
    /// Build a raw call from its wire fields.
    pub const fn new(number: u64, args: [u64; MAX_SYSCALL_ARGS]) -> Self {
        Self { number, args }
    }
}

/// Copy-in/out access to the calling process's address space.
///
/// The live entry stub implements this with an SMAP-aware page-table copy;
/// host tests back it with a bounded byte map. `false` is a *refusal*, not a
/// rollback promise:
///
/// - on `read`, no bytes are taken into the kernel-owned payload, so dispatch
///   refuses before delivering anything;
/// - on `write`, the queued message **must stay queued**. A real copy can
///   fault after earlier bytes landed, so the destination contents are
///   unspecified; only the mailbox contract is guaranteed.
pub trait UserMemory {
    /// Copy `dst.len()` bytes from `addr` into `dst`. On `false`, `dst` may be
    /// partially filled; dispatch must not deliver it.
    fn read(&mut self, addr: u64, dst: &mut [u8]) -> bool;

    /// Copy `src` to `addr`. On `false`, `addr` may hold partial bytes;
    /// dispatch must keep the message queued.
    fn write(&mut self, addr: u64, src: &[u8]) -> bool;
}

/// Address space for exactly one entry, snapshotted from the kernel current
/// record.
///
/// Deliberately carries no pid/root argument at the call site: the stub cannot
/// aim a copy at another process's address space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CurrentAddressSpace {
    root: u64,
}

impl CurrentAddressSpace {
    /// Owned page-table root of the current process.
    pub const fn root(self) -> u64 {
        self.root
    }
}

/// Snapshot the kernel current process's address space, refusing a missing or
/// terminated current and a current that owns no root.
pub fn current_address_space(table: &ProcessTable) -> Result<CurrentAddressSpace, SyscallError> {
    let pid = current_pid(table)?;
    let root = table
        .get(pid)
        .and_then(|process| process.address_space())
        .ok_or(SyscallError::AddressSpaceMissing)?;
    Ok(CurrentAddressSpace { root })
}

/// What the live entry stub must do after one call.
///
/// `#[must_use]` only catches a *bare-statement* discard: `enter(..);` warns,
/// but `let _ = enter(..)` does **not** (rustc literally suggests that form to
/// silence the lint), and matching `SwitchAway(_)` then dropping the payload is
/// silent too. So an `Exit` can still resume a destroyed process without
/// running [`DeferredExit::finish`] (REVIEW #954 finding 3). The ordering test
/// below is the executable gate for that shape; the attribute is not.
#[must_use = "handle EntryOutcome; SwitchAway must load the next CR3 then call finish"]
#[derive(Debug, PartialEq, Eq)]
pub enum EntryOutcome {
    /// Return this `rax` value to the frame the stub entered from.
    Return(Result<u64, SyscallError>),
    /// The current process was terminated by `Exit`. The stub must switch
    /// away; it must never resume (or `iret` to) the destroyed process.
    ///
    /// The payload's page-table root is the frame that is still loaded in
    /// `CR3`; #58(b) keeps it out of the `release` callback so the stub can
    /// free it only after loading the next address space, never before.
    /// [`DeferredExit::finish`] is the one consuming cleanup call: it frees
    /// the root and returns [`CleanupIncomplete`] for any refused release
    /// (#58(c), REVIEW #950). A stub must idle/hlt on `Err` instead of
    /// reporting a clean exit.
    ///
    /// **Guard lifetime:** the caller must keep the [`IrqGuard`] passed to
    /// [`enter`] alive until this switch-away completes — including the
    /// `CR3` load and the deferred root free. Both happen after `enter`
    /// returns. Dropping the guard first lets a timer tick rebind
    /// `current`/`CR3` in that window, so the stub could switch to a stale
    /// target or free a root that is still loaded.
    SwitchAway(DeferredExit),
}

/// Resources an `Exit` could not free before the switch-away.
///
/// The deferred member is the active page-table root (#58(b)): freeing the
/// frame the CPU is currently walking would pull the table out from under the
/// running stub. [`enter`] detects it while draining the terminated record and
/// returns it here instead of passing it to the `release` callback. Every
/// other resource is still released inline through that callback.
///
/// `leaked` counts descriptors whose inline release was **refused** (the
/// callback returned `false` and retained them). It is not a success field:
/// #58(c) requires the stub to treat a non-zero count as an incomplete
/// shutdown and idle/hlt (fail loud) rather than resume or claim a clean exit.
// REVIEW #945 finding 1 / #947 / #950: not `Copy` (and not `Clone`) so the
// withheld root can be offered to the allocator exactly once — `finish`
// consumes the value and there is no raw descriptor escape hatch. Neither the
// getter nor the old bool return warned when ignored, so `finish` returns a
// `#[must_use]` `Result` that folds the leaked count and the refused root free
// into one unavoidable check.
#[must_use = "call finish after loading the next CR3; the withheld root leaks otherwise"]
#[derive(Debug, PartialEq, Eq)]
pub struct DeferredExit {
    root: Option<Resource>,
    leaked: u64,
}

/// Why the post-switch cleanup could not complete (REVIEW #950).
///
/// Returned by [`DeferredExit::finish`]. The stub must idle/hlt rather than
/// resume or claim a clean exit whenever this is `Err`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CleanupIncomplete {
    leaked: u64,
    root_refused: bool,
}

impl CleanupIncomplete {
    /// Descriptors whose inline `release` was refused during the drain.
    pub const fn leaked(&self) -> u64 {
        self.leaked
    }

    /// Whether the post-switch root free was refused (the callback retained
    /// the descriptor).
    pub const fn root_refused(&self) -> bool {
        self.root_refused
    }
}

impl DeferredExit {
    /// No deferred root and no refused releases (the exiting process owned
    /// nothing the drain had to refuse).
    pub const fn empty() -> Self {
        Self {
            root: None,
            leaked: 0,
        }
    }

    /// The page-table root the caller still owns, if any.
    pub const fn page_table_root(&self) -> Option<u64> {
        match self.root {
            Some(resource) => match resource.kind() {
                ResourceKind::PageTable { root } => Some(root),
                _ => None,
            },
            None => None,
        }
    }

    /// Descriptors whose inline `release` was refused while draining the
    /// terminated record. Non-zero means cleanup was incomplete (#58(c)).
    /// [`finish`](Self::finish) folds this into its `Err`; keep the getter for
    /// tests and telemetry.
    pub const fn leaked(&self) -> u64 {
        self.leaked
    }

    /// Finish the switch-away cleanup: free the withheld root now that the
    /// next address space is loaded, then report whether anything leaked.
    ///
    /// Consuming form of the post-switch cleanup (REVIEW #945 finding 1 /
    /// #947 / #950): the descriptor is offered to `release` exactly once and
    /// cannot be extracted as a raw (`Copy`) value first, so a second free is
    /// a compile error. `release` is always called for an owned root, even
    /// when the drain already leaked, so no root is silently abandoned.
    ///
    /// Returns `Err(CleanupIncomplete)` when the `Exit` drain refused a
    /// descriptor (`leaked != 0`) **or** this root free was refused. The
    /// `Result` is `#[must_use]`: a stub that forgets to handle an incomplete
    /// shutdown gets a compile warning instead of resuming a destroyed
    /// process or reporting a clean exit. The stub must idle/hlt on `Err`.
    pub fn finish(self, release: impl FnOnce(Resource) -> bool) -> Result<(), CleanupIncomplete> {
        let root_refused = match self.root {
            Some(root) => !release(root),
            None => false,
        };
        if self.leaked != 0 || root_refused {
            Err(CleanupIncomplete {
                leaked: self.leaked,
                root_refused,
            })
        } else {
            Ok(())
        }
    }
}

/// Refuses every copy; used for calls that never touch user memory.
struct RefusingMemory;

impl UserMemory for RefusingMemory {
    fn read(&mut self, _addr: u64, _dst: &mut [u8]) -> bool {
        false
    }

    fn write(&mut self, _addr: u64, _src: &[u8]) -> bool {
        false
    }
}

/// Host-modelled live entry: one per-call address-space snapshot, memory
/// opened for that root, and `Exit` converted into a switch-away.
///
/// `gate` is held for the whole call (snapshot → open → dispatch), so IRQs
/// stay masked and a timer preemption cannot rebind the current process
/// between the snapshot and its use. The reference type makes an ungated live
/// call site a compile error (same contract as `Scheduler::dispatch_gated`).
/// It is a call-site convention, not an IF-off proof: the token is `Copy`, so
/// the caller must not `sti` (or drop the guard) while it is alive.
///
/// For [`EntryOutcome::SwitchAway`] the guard must outlive the **caller's**
/// switch-away too: the `CR3` load and the deferred root free happen after
/// this function returns (see [`EntryOutcome::SwitchAway`]).
///
/// `open` receives the current root and returns the copy backend for it (the
/// live gate will walk the page tables; host tests back it with a fake map).
/// It is only called for `Send`/`Recv`. `release` routes `Exit` through
/// [`ProcessTable::terminate_with`] so owned frames go back to their
/// allocator; the **active page-table root is withheld** from `release` and
/// returned in [`EntryOutcome::SwitchAway`] instead (#58(b)). A releaser
/// returning `false` still switches away (the record is already destroyed);
/// the callback retains the refused descriptor and the count rides in
/// [`DeferredExit::leaked`] so the stub idles/hlts instead of claiming a
/// clean exit (#58(c)).
#[must_use = "handle the EntryOutcome; Exit must switch away and finish cleanup"]
pub fn enter<M: UserMemory>(
    table: &mut ProcessTable,
    call: RawSyscall,
    _gate: &IrqGuard,
    open: impl FnOnce(CurrentAddressSpace) -> M,
    release: impl FnMut(Resource) -> bool,
) -> EntryOutcome {
    let Some(number) = SyscallNumber::from_raw(call.number) else {
        return EntryOutcome::Return(Err(SyscallError::UnknownSyscall));
    };
    match number {
        // These never touch user memory, so they do not need an address space
        // (the ABI handshake must work before one exists).
        SyscallNumber::AbiVersion | SyscallNumber::GetPid => {
            EntryOutcome::Return(dispatch(table, call, &mut RefusingMemory))
        }
        SyscallNumber::Exit => match exit_current_with(table, release) {
            Ok(deferred) => EntryOutcome::SwitchAway(deferred),
            Err(error) => EntryOutcome::Return(Err(error)),
        },
        SyscallNumber::Send | SyscallNumber::Recv => {
            let space = match current_address_space(table) {
                Ok(space) => space,
                Err(error) => return EntryOutcome::Return(Err(error)),
            };
            let mut memory = open(space);
            EntryOutcome::Return(dispatch(table, call, &mut memory))
        }
    }
}

/// Complete a [`EntryOutcome::SwitchAway`] in the one order the live stub may
/// use (REVIEW #945 finding 2 / #952): load the next address space, then run
/// the consuming [`DeferredExit::finish`] while `gate` is still borrowed, and
/// diverge through `idle` on an incomplete shutdown.
///
/// `load_next_cr3` performs the real `CR3` load (host tests record it). The
/// live stub must load through [`crate::cpu::write_cr3_raw`], **not** the
/// gated bring-up [`crate::cpu::write_cr3`]: the latter emits a COM1 trace and
/// can park, which must never ride a per-switch path (REVIEW #958). It always
/// runs **before** `release`, so the withheld root can never be freed while
/// the CPU is still walking it (#58(b)). `idle` receives the
/// [`CleanupIncomplete`] error and cannot return (`hlt` loop in the guest);
/// returning [`Infallible`](core::convert::Infallible) means a stub built on
/// this call cannot resume a destroyed process or report a clean exit on a
/// refused cleanup (#58(c) / #950).
///
/// `gate` should be the same [`IrqGuard`] held across [`enter`]. Borrowing it
/// here only *records* that convention: the token is `Copy` and `Drop`-less
/// (`cpu.rs`), so a shared reference keeps nothing alive and enforces no
/// `cli`/`sti` ordering (REVIEW #954 finding 4). The recording-fake-stub test
/// is the executable ordering gate; live IF-off proof belongs to the #57 QEMU
/// trace.
pub fn complete_switch_away(
    deferred: DeferredExit,
    _gate: &IrqGuard,
    load_next_cr3: impl FnOnce(),
    release: impl FnOnce(Resource) -> bool,
    idle: impl FnOnce(CleanupIncomplete) -> core::convert::Infallible,
) {
    load_next_cr3();
    if let Err(incomplete) = deferred.finish(release) {
        // `idle` returns `Infallible`, so it cannot fall through to a resume.
        idle(incomplete);
    }
}

/// Terminate only the kernel current process, routing its resources through
/// `release` **except** the active page-table root.
///
/// The active root is snapshotted from the record before termination and
/// withheld from `release` (#58(b)), because that frame is still in `CR3`.
/// Withdrawing it from the drain is safe here: the record is the sole owner
/// (single-address-space invariant) and the caller receives the descriptor
/// back in [`DeferredExit`] to free after the switch. All other resources,
/// including frames mapped by those tables, keep the existing inline release
/// ordering.
///
/// The result is decided by **record presence** alone, never by the error
/// kind: [`ProcessTable::terminate_with`] removes the slot (and clears the
/// current binding) before returning for every outcome except `UnknownPid`,
/// whose meaning is precisely "the current binding names no record". Either
/// way there is nothing left to resume, so the caller switches away instead of
/// carrying an error back into a dead frame. That is also why the raw binding
/// is used instead of [`current_pid`], which deliberately refuses dead records
/// for read-only calls.
///
/// `UnknownPid` is unreachable through the scheduler API (`set_current`,
/// `spawn` and `terminate` keep the binding on a live slot), so it is flagged
/// as an invariant breach in debug builds while release builds still fail
/// safe. A live record that somehow survives an error is *not* switch-away:
/// returning `ExitFailed` then lets the stub resume a process that still
/// exists, and the deferred slot stays `None` because a record that was never
/// drained still owns its root.
///
/// A refused inline release (`terminate_with` reports `ReleaseFailed`) is not
/// discarded into a silent success (#58(c)): the callback retains the
/// descriptor, the refusal is counted, and the count rides in
/// [`DeferredExit::leaked`] for the stub to idle/hlt on.
fn exit_current_with(
    table: &mut ProcessTable,
    mut release: impl FnMut(Resource) -> bool,
) -> Result<DeferredExit, SyscallError> {
    let pid = table.current_pid().ok_or(SyscallError::NoCurrentProcess)?;
    let active_root = table.get(pid).and_then(|process| process.address_space());
    let mut deferred = None;
    let mut leaked = 0u64;
    let result = table.terminate_with(pid, |resource| {
        if let ResourceKind::PageTable { root } = resource.kind() {
            if Some(root) == active_root {
                deferred = Some(resource);
                return true;
            }
        }
        if release(resource) {
            true
        } else {
            leaked = leaked.saturating_add(1);
            false
        }
    });
    let present = table.get(pid).is_some();
    debug_assert!(
        present || !matches!(result, Err(ProcessError::UnknownPid)),
        "current binding named a pid with no process record"
    );
    if present {
        Err(SyscallError::ExitFailed)
    } else {
        Ok(DeferredExit {
            root: deferred,
            leaked,
        })
    }
}

/// Validate a user buffer for a call whose payload is bounded by
/// [`MAX_MESSAGE_BYTES`] (currently only `Send`).
///
/// A zero-length buffer ignores `addr` (an empty message is legal and copies
/// nothing). Otherwise `addr` must be non-null, below [`USER_ADDRESS_TOP`],
/// and `addr + len` must not wrap or cross into the kernel half. Returns the
/// validated length so callers cannot keep using the raw unvalidated value.
pub const fn validate_user_buffer(addr: u64, len: u64) -> Result<u64, SyscallError> {
    if len == 0 {
        return Ok(0);
    }
    if len > MAX_MESSAGE_BYTES as u64 {
        return Err(SyscallError::MessageTooLarge);
    }
    match validate_user_range(addr, len) {
        Ok(()) => Ok(len),
        Err(error) => Err(error),
    }
}

/// Validate a receive destination range.
///
/// Unlike [`validate_user_buffer`] the capacity is **not** bounded by
/// [`MAX_MESSAGE_BYTES`]: a caller may hand over a larger buffer and still
/// receive any legal message. The range rules are identical (zero capacity
/// ignores `addr`, otherwise non-null, low canonical half, no overflow).
pub const fn validate_user_capacity(addr: u64, cap: u64) -> Result<u64, SyscallError> {
    if cap == 0 {
        return Ok(0);
    }
    match validate_user_range(addr, cap) {
        Ok(()) => Ok(cap),
        Err(error) => Err(error),
    }
}

/// Shared non-empty user-range check: non-null, low canonical half, no
/// overflow past [`USER_ADDRESS_TOP`].
const fn validate_user_range(addr: u64, len: u64) -> Result<(), SyscallError> {
    if addr == 0 || addr >= USER_ADDRESS_TOP {
        return Err(SyscallError::BadUserBuffer);
    }
    match addr.checked_add(len) {
        Some(end) if end <= USER_ADDRESS_TOP => Ok(()),
        _ => Err(SyscallError::BadUserBuffer),
    }
}

/// Copy `dst.len()` bytes from user address `addr` in the address space rooted
/// at `root` into kernel-owned `dst` (S11 slice3u, the real copy-in backend).
///
/// The range must already be validated by [`validate_user_buffer`] /
/// [`validate_user_capacity`]; this function still checks every page it walks,
/// so a hostile or stale mapping fails closed instead of reaching kernel
/// memory:
///
/// - `lookup(phys)` resolves a **physical** paging-structure base to its live
///   `[u64; 512]` frame (the guest passes `phys_to_table_ptr`, host tests a
///   plain-array closure).
/// - `read_phys(phys, dst)` copies bytes out of physical memory at the exact
///   translated address for one chunk.
///
/// Refusal (returns `false`, `dst` may be partially filled) on a missing
/// table, cleared `PRESENT`, a non-canonical address, or an entry without
/// `USER`. The `USER` check is what stops a CPL3 caller from naming a
/// supervisor mapping and having the kernel copy it on its behalf. Unlike the
/// fault-path walkers, this copy uses [`walk_full_user_flags`], which ANDs the
/// rights over **every** entry on the path: hardware requires `USER` in each
/// paging-structure entry (and `WRITABLE` in each for a write), so the copy
/// enforces the MMU's all-level rule locally instead of assuming the builder
/// chain keeps `USER`/`WRITABLE` at the upper levels (S11 slice3u follow-up,
/// REVIEW #1011 finding).
///
/// Chunks never cross a page boundary: each iteration re-walks, so a range may
/// span pages (including large-page leaves, whose in-page offset the walker
/// already applies).
#[must_use]
pub fn copy_from_user<'a, L, R>(
    root: u64,
    addr: u64,
    dst: &mut [u8],
    lookup: &L,
    read_phys: &mut R,
) -> bool
where
    L: Fn(u64) -> Option<&'a [u64; 512]>,
    R: FnMut(u64, &mut [u8]) -> bool,
{
    walk_user_chunks(root, addr, dst.len(), lookup, false, |phys, chunk, done| {
        read_phys(phys, &mut dst[done..done + chunk])
    })
}

/// Copy `src` to user address `addr` in the address space rooted at `root`
/// (S11 slice3u, the real copy-out backend).
///
/// Same walk/refusal contract as [`copy_from_user`], plus the leaf must be
/// `WRITABLE`: a read-only user page is refused rather than silently written
/// by the supervisor. On `false` the destination may hold partial bytes; the
/// caller (`Recv`) keeps the message queued, so nothing is lost.
#[must_use]
pub fn copy_to_user<'a, L, R>(
    root: u64,
    addr: u64,
    src: &[u8],
    lookup: &L,
    write_phys: &mut R,
) -> bool
where
    L: Fn(u64) -> Option<&'a [u64; 512]>,
    R: FnMut(u64, &[u8]) -> bool,
{
    walk_user_chunks(root, addr, src.len(), lookup, true, |phys, chunk, done| {
        write_phys(phys, &src[done..done + chunk])
    })
}

/// Payload the live CPL3 `Send` probe stages, and the bytes the syscall handler
/// re-reads out of the receiver's mailbox to prove delivery end-to-end (S11
/// slice3v follow-up, REVIEW #1018 finding 2). The boot caller stages exactly
/// this buffer, so a `Send` that read the wrong bytes cannot match.
pub const PROBE_SEND_PAYLOAD: &[u8; 5] = b"ping!";

/// Refuse the null frame before a raw identity copy (S11 slice3v follow-up,
/// REVIEW #1018 finding 3). The frame allocator can hand out physical frame 0,
/// and a USER page backed by it would make the `phys as *const u8` copy a null
/// dereference; [`identity_table_ptr`] already refuses null through `as_ref`, so
/// the data callbacks must match it explicitly.
fn guest_frame_ok(phys: u64) -> bool {
    phys != 0
}

/// Guest backend for [`UserMemory`]: the live caller root plus the real
/// page-table copy (S11 slice3v).
///
/// Guest-only: host tests exercise [`copy_from_user`] / [`copy_to_user`]
/// directly against a fake lookup. `read`/`write` translate every page through
/// [`walk_full_user_flags`] (all-level `PRESENT | USER`, plus `WRITABLE` for
/// writes) and then copy at the translated physical address. Post-EBS OVMF
/// identity-maps RAM, so `phys == virt` for the table lookup and the byte copy.
#[cfg(not(test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestUserMemory {
    root: u64,
}

#[cfg(not(test))]
impl GuestUserMemory {
    /// Open the copy backend for the current process's root.
    pub const fn new(root: u64) -> Self {
        Self { root }
    }
}

/// Identity-map a physical paging-structure base to its live frame.
///
/// # Safety
/// Guest-only, post-EBS: `phys` must be the base of a live page table reachable
/// from the caller's own root, which the firmware identity mapping makes
/// readable as a virtual address. The copy gate already refused a missing
/// table before any leaf is used; a hostile *upper* pointer would still be
/// dereferenced here, which is the same trust the other guest walkers extend
/// to the live table chain.
#[cfg(not(test))]
unsafe fn identity_table_ptr<'a>(phys: u64) -> Option<&'a [u64; 512]> {
    // SAFETY: caller contract above.
    unsafe { (phys as *const [u64; 512]).as_ref() }
}

#[cfg(not(test))]
impl UserMemory for GuestUserMemory {
    fn read(&mut self, addr: u64, dst: &mut [u8]) -> bool {
        let lookup = |phys| unsafe { identity_table_ptr(phys) };
        copy_from_user(self.root, addr, dst, &lookup, &mut |phys, out| {
            // REVIEW #1018 finding 3: frame 0 is a legal allocator result, so
            // fail closed here instead of dereferencing null.
            if !guest_frame_ok(phys) {
                return false;
            }
            // SAFETY: the walk translated this to a present USER page in
            // the caller's own root; identity-mapped RAM is safe to read.
            unsafe {
                core::ptr::copy_nonoverlapping(phys as *const u8, out.as_mut_ptr(), out.len());
            }
            true
        })
    }

    fn write(&mut self, addr: u64, src: &[u8]) -> bool {
        let lookup = |phys| unsafe { identity_table_ptr(phys) };
        copy_to_user(self.root, addr, src, &lookup, &mut |phys, input| {
            // REVIEW #1018 finding 3: frame 0 is a legal allocator result, so
            // fail closed here instead of dereferencing null.
            if !guest_frame_ok(phys) {
                return false;
            }
            // SAFETY: the walk proved present USER+WRITABLE at every level
            // for this page in the caller's own root; identity-mapped RAM
            // is safe to write. The slice is one page, never a boundary
            // crossing (the walk chunks by page).
            unsafe {
                core::ptr::copy_nonoverlapping(input.as_ptr(), phys as *mut u8, input.len());
            }
            // S11 slice3v (REVIEW #1018 finding 1): read the bytes back through
            // the same frame the walk selected. This proves the store landed in
            // that frame, NOT that the leaf is the right one (a wrong-but-live
            // leaf would read back its own bytes). Translation correctness is
            // pinned by the host page-boundary test; end-to-end payload content
            // is proven by the receiver-mailbox `SENDPROOF` gate.
            let dst = phys as *const u8;
            let mut i = 0usize;
            while i < input.len() {
                // SAFETY: same live frame, just written; `i < len`.
                if unsafe { *dst.add(i) } != input[i] {
                    return false;
                }
                i += 1;
            }
            true
        })
    }
}

/// Shared page-by-page walk behind [`copy_from_user`] / [`copy_to_user`].
///
/// `visit(phys, chunk_len, done)` moves one chunk that lies inside a single
/// page; `done` is its byte offset into the caller's range. Returns `false` on
/// the first page the walker or permission gate refuses; earlier chunks have
/// already been visited (the trait's documented partial-copy contract).
fn walk_user_chunks<'a, L, V>(
    root: u64,
    addr: u64,
    len: usize,
    lookup: &L,
    require_writable: bool,
    mut visit: V,
) -> bool
where
    L: Fn(u64) -> Option<&'a [u64; 512]>,
    V: FnMut(u64, usize, usize) -> bool,
{
    let mut done = 0usize;
    while done < len {
        let Some(va) = addr.checked_add(done as u64) else {
            return false;
        };
        let page_offset = va & PAGE_OFFSET_MASK;
        let chunk = (len - done).min((PAGE_SIZE - page_offset) as usize);
        let Ok((phys, flags)) = walk_full_user_flags(root, va, lookup) else {
            return false;
        };
        let required = if require_writable {
            PageFlags::PRESENT | PageFlags::USER | PageFlags::WRITABLE
        } else {
            PageFlags::PRESENT | PageFlags::USER
        };
        if !flags.contains(required) || !visit(phys, chunk, done) {
            return false;
        }
        done += chunk;
    }
    true
}

/// Current pid for the ABI, re-checking the record state.
///
/// `ProcessTable::current_pid` is advisory because an in-place
/// `Process::terminate` cannot clear the binding; a read-only call must not
/// report a dead pid as live, so this refuses a terminated record instead of
/// trusting the binding alone.
fn current_pid(table: &ProcessTable) -> Result<u64, SyscallError> {
    let pid = table.current_pid().ok_or(SyscallError::NoCurrentProcess)?;
    match table.get(pid) {
        Some(process) if process.state() != ProcessState::Terminated => Ok(pid),
        _ => Err(SyscallError::NoCurrentProcess),
    }
}

/// Dispatch one raw call against the live [`ProcessTable`].
///
/// Never panics and never mutates on refusal. `user` is only touched for
/// `Send`/`Recv`, and only after the range validates, so a hostile pointer
/// cannot partially deliver a message or consume a queued one.
///
/// `Exit` returns `Ok(0)` here for wire uniformity; a live stub must call
/// [`enter`] (or treat a successful `Exit` as [`EntryOutcome::SwitchAway`]) and
/// must not resume the destroyed caller.
pub fn dispatch(
    table: &mut ProcessTable,
    call: RawSyscall,
    user: &mut impl UserMemory,
) -> Result<u64, SyscallError> {
    let number = SyscallNumber::from_raw(call.number).ok_or(SyscallError::UnknownSyscall)?;
    match number {
        SyscallNumber::AbiVersion => Ok(SYSCALL_ABI_VERSION),
        SyscallNumber::GetPid => current_pid(table),
        SyscallNumber::Send => {
            let to = call.args[0];
            let addr = call.args[1];
            let len = validate_user_buffer(addr, call.args[2])?;
            // #58(d): reject an unknown/terminated sender or destination, or a
            // full receiver mailbox, before copying, so a doomed message never
            // touches user memory.
            table
                .validate_send_current(to)
                .map_err(SyscallError::from_ipc)?;
            let mut payload = [0u8; MAX_MESSAGE_BYTES];
            let len = len as usize;
            if len != 0 && !user.read(addr, &mut payload[..len]) {
                return Err(SyscallError::BadUserBuffer);
            }
            table
                .send_current(to, &payload[..len])
                .map(|sent| sent as u64)
                .map_err(SyscallError::from_ipc)
        }
        SyscallNumber::Recv => {
            let addr = call.args[0];
            let cap = validate_user_capacity(addr, call.args[1])? as usize;
            match table.recv_current_with(|message| {
                if message.len() > cap {
                    return Err(SyscallError::BufferTooSmall);
                }
                if message.is_empty() || user.write(addr, message.bytes()) {
                    Ok(())
                } else {
                    Err(SyscallError::BadUserBuffer)
                }
            }) {
                Ok(message) => Ok(message.len() as u64),
                Err(RecvError::CopyOut(error)) => Err(error),
                Err(RecvError::Ipc(error)) => Err(SyscallError::from_ipc(error)),
            }
        }
        SyscallNumber::Exit => {
            // A live stub goes through `enter`, which converts this success
            // into `SwitchAway` and releases frames via `terminate_with`; this
            // arm stays for direct dispatch tests and allocator-free callers.
            let pid = current_pid(table)?;
            table
                .terminate(pid)
                .map(|_released| 0)
                .map_err(|_| SyscallError::ExitFailed)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::page_table::{page_table_index, pte_encode, PTE_PS_BIT};
    use crate::process::ResourceKind;
    use std::vec::Vec;

    const BASE: u64 = 0x0000_0000_4000_0000;

    /// Bounded host stand-in for user memory at `BASE`.
    struct Mem {
        bytes: Vec<u8>,
        refuse: bool,
        reads: usize,
    }

    impl Mem {
        fn with(bytes: &[u8]) -> Self {
            Self {
                bytes: bytes.to_vec(),
                refuse: false,
                reads: 0,
            }
        }

        fn refusing(bytes: &[u8]) -> Self {
            Self {
                bytes: bytes.to_vec(),
                refuse: true,
                reads: 0,
            }
        }

        fn buffer(cap: usize) -> Self {
            Self {
                bytes: std::vec![0u8; cap],
                refuse: false,
                reads: 0,
            }
        }
    }

    impl UserMemory for Mem {
        fn read(&mut self, addr: u64, dst: &mut [u8]) -> bool {
            self.reads += 1;
            if self.refuse {
                return false;
            }
            let Some(off) = addr.checked_sub(BASE) else {
                return false;
            };
            let off = off as usize;
            let Some(end) = off.checked_add(dst.len()) else {
                return false;
            };
            match self.bytes.get(off..end) {
                Some(src) => {
                    dst.copy_from_slice(src);
                    true
                }
                None => false,
            }
        }

        fn write(&mut self, addr: u64, src: &[u8]) -> bool {
            if self.refuse {
                return false;
            }
            let Some(off) = addr.checked_sub(BASE) else {
                return false;
            };
            let off = off as usize;
            let Some(end) = off.checked_add(src.len()) else {
                return false;
            };
            match self.bytes.get_mut(off..end) {
                Some(dst) => {
                    dst.copy_from_slice(src);
                    true
                }
                None => false,
            }
        }
    }

    fn call(number: u64, args: [u64; MAX_SYSCALL_ARGS]) -> RawSyscall {
        RawSyscall::new(number, args)
    }

    fn table_with_current() -> ProcessTable {
        let mut table = ProcessTable::new();
        table.spawn(1).unwrap();
        table.spawn(2).unwrap();
        table.set_current(1).unwrap();
        table
    }

    #[test]
    fn abi_handshake_pins_number_and_version() {
        assert_eq!(SYSCALL_ABI_VERSION, 1);
        assert_eq!(SyscallNumber::AbiVersion.raw(), 1);
        assert_eq!(SyscallNumber::from_raw(1), Some(SyscallNumber::AbiVersion));
        assert_eq!(SyscallNumber::GetPid.raw(), 2);
        assert_eq!(SyscallNumber::from_raw(2), Some(SyscallNumber::GetPid));
        assert_eq!(SyscallNumber::Send.raw(), 3);
        assert_eq!(SyscallNumber::from_raw(3), Some(SyscallNumber::Send));
        assert_eq!(SyscallNumber::Recv.raw(), 4);
        assert_eq!(SyscallNumber::from_raw(4), Some(SyscallNumber::Recv));
        assert_eq!(SyscallNumber::Exit.raw(), 5);
        assert_eq!(SyscallNumber::from_raw(5), Some(SyscallNumber::Exit));
        let mut table = ProcessTable::new();
        let mut mem = Mem::with(b"");
        // No current process, no spawn: the handshake still succeeds, so a
        // program can negotiate before anything else exists.
        assert_eq!(
            dispatch(&mut table, call(1, [0; 3]), &mut mem),
            Ok(SYSCALL_ABI_VERSION)
        );
    }

    #[test]
    fn published_error_codes_are_stable_and_negative() {
        let codes = [
            SyscallError::UnknownSyscall,
            SyscallError::BadUserBuffer,
            SyscallError::NoCurrentProcess,
            SyscallError::UnknownPid,
            SyscallError::SelfSend,
            SyscallError::MailboxFull,
            SyscallError::MessageTooLarge,
            SyscallError::SenderTerminated,
            SyscallError::ReceiverTerminated,
            SyscallError::MailboxEmpty,
            SyscallError::BufferTooSmall,
            SyscallError::ExitFailed,
            SyscallError::AddressSpaceMissing,
        ];
        assert_eq!(SyscallError::UnknownSyscall.code(), -1);
        assert_eq!(SyscallError::BufferTooSmall.code(), -11);
        assert_eq!(SyscallError::ExitFailed.code(), -12);
        assert_eq!(SyscallError::AddressSpaceMissing.code(), -13);
        for (i, error) in codes.iter().enumerate() {
            assert_eq!(error.code(), -((i as i64) + 1), "code drift at {error:?}");
            assert!(
                error.code() < 0,
                "success is >= 0, so {error:?} must be < 0"
            );
        }
    }

    #[test]
    fn unknown_syscall_refuses_without_side_effects() {
        let mut table = table_with_current();
        let mut mem = Mem::with(b"hello");
        for number in [0u64, 6, u64::MAX] {
            assert_eq!(
                dispatch(&mut table, call(number, [2, BASE, 5]), &mut mem),
                Err(SyscallError::UnknownSyscall)
            );
        }
        assert_eq!(table.get(2).unwrap().mailbox_len(), 0);
        assert_eq!(table.get(1).unwrap().mailbox_len(), 0);
    }

    #[test]
    fn getpid_returns_kernel_bound_current_only() {
        let mut table = ProcessTable::new();
        let mut mem = Mem::with(b"");
        assert_eq!(
            dispatch(&mut table, call(2, [0; 3]), &mut mem),
            Err(SyscallError::NoCurrentProcess)
        );
        table.spawn(7).unwrap();
        table.set_current(7).unwrap();
        assert_eq!(dispatch(&mut table, call(2, [0; 3]), &mut mem), Ok(7));
        // A caller-supplied argument is never the identity source.
        assert_eq!(dispatch(&mut table, call(2, [99, 99, 99]), &mut mem), Ok(7));
        // An in-place terminate leaves the advisory binding set; GetPid must
        // still refuse rather than report a dead pid as current.
        table.get_mut(7).unwrap().terminate().unwrap();
        assert_eq!(
            dispatch(&mut table, call(2, [0; 3]), &mut mem),
            Err(SyscallError::NoCurrentProcess)
        );
    }

    #[test]
    fn send_uses_kernel_current_and_copies_user_bytes() {
        let mut table = table_with_current();
        let mut mem = Mem::with(b"hello");
        assert_eq!(dispatch(&mut table, call(3, [2, BASE, 5]), &mut mem), Ok(5));
        let message = table.recv(2).unwrap();
        assert_eq!(message.from(), 1, "sender must be the kernel current");
        assert_eq!(message.bytes(), b"hello");
        assert_eq!(table.get(2).unwrap().mailbox_len(), 0);
        // Empty payload is legal and copies nothing.
        assert_eq!(dispatch(&mut table, call(3, [2, 0, 0]), &mut mem), Ok(0));
        let empty = table.recv(2).unwrap();
        assert_eq!(empty.from(), 1);
        assert!(empty.is_empty());
    }

    #[test]
    fn send_refuses_bad_user_ranges_fail_closed() {
        let mut table = table_with_current();
        let mut mem = Mem::with(b"hello");
        let probes = [
            (0u64, 1u64, SyscallError::BadUserBuffer),
            (BASE + 1, 5, SyscallError::BadUserBuffer),
            (USER_ADDRESS_TOP - 1, 2, SyscallError::BadUserBuffer),
            (USER_ADDRESS_TOP, 1, SyscallError::BadUserBuffer),
            (u64::MAX, 1, SyscallError::BadUserBuffer),
            (u64::MAX, u64::MAX, SyscallError::MessageTooLarge),
            (
                BASE,
                (MAX_MESSAGE_BYTES as u64) + 1,
                SyscallError::MessageTooLarge,
            ),
        ];
        for (addr, len, expected) in probes {
            assert_eq!(
                dispatch(&mut table, call(3, [2, addr, len]), &mut mem),
                Err(expected),
                "probe addr={addr:#x} len={len}"
            );
            assert_eq!(
                table.get(2).unwrap().mailbox_len(),
                0,
                "refused probe must not deliver"
            );
        }
        // A copy-in refusal happens after validation but before delivery.
        let mut refusing = Mem::refusing(b"hello");
        assert_eq!(
            dispatch(&mut table, call(3, [2, BASE, 5]), &mut refusing),
            Err(SyscallError::BadUserBuffer)
        );
        assert_eq!(table.get(2).unwrap().mailbox_len(), 0);
    }

    #[test]
    fn send_validates_destination_before_reading_user_memory() {
        // #58(d): an unknown or dead destination, a dead sender, or a full
        // receiver mailbox must be refused before the copy-in, so a doomed
        // send never touches user memory (a real SMAP-backed read can fault
        // there).
        let mut table = table_with_current();
        let mut mem = Mem::with(b"hello");

        assert_eq!(
            dispatch(&mut table, call(3, [99, BASE, 5]), &mut mem),
            Err(SyscallError::UnknownPid)
        );
        assert_eq!(
            mem.reads, 0,
            "unknown destination must not read user memory"
        );

        let mut dead = ProcessTable::new();
        dead.spawn(1).unwrap();
        dead.spawn(2).unwrap();
        dead.set_current(1).unwrap();
        dead.get_mut(2).unwrap().terminate().unwrap();
        assert_eq!(
            dispatch(&mut dead, call(3, [2, BASE, 5]), &mut mem),
            Err(SyscallError::ReceiverTerminated)
        );
        assert_eq!(mem.reads, 0, "dead receiver must not read user memory");

        let mut dead_sender = ProcessTable::new();
        dead_sender.spawn(1).unwrap();
        dead_sender.spawn(2).unwrap();
        dead_sender.set_current(1).unwrap();
        dead_sender.get_mut(1).unwrap().terminate().unwrap();
        assert_eq!(
            dispatch(&mut dead_sender, call(3, [2, BASE, 5]), &mut mem),
            Err(SyscallError::SenderTerminated)
        );
        assert_eq!(mem.reads, 0, "dead sender must not read user memory");

        // Positive control: a deliverable send still copies exactly once.
        assert_eq!(dispatch(&mut table, call(3, [2, BASE, 5]), &mut mem), Ok(5));
        assert_eq!(mem.reads, 1);
    }

    #[test]
    fn send_refuses_full_mailbox_before_reading_user_memory() {
        // REVIEW #940: a full mailbox is undeliverable too. The capacity check
        // must run before copy-in, otherwise a faulting buffer turns the
        // expected MailboxFull into BadUserBuffer after touching user memory.
        let mut table = table_with_current();
        for _ in 0..crate::process::MAX_MESSAGES {
            table.send_current(2, b"x").unwrap();
        }
        let mut mem = Mem::refusing(b"hello");
        assert_eq!(
            dispatch(&mut table, call(3, [2, BASE, 5]), &mut mem),
            Err(SyscallError::MailboxFull)
        );
        assert_eq!(mem.reads, 0, "full mailbox must not read user memory");
        assert_eq!(
            table.get(2).unwrap().mailbox_len(),
            crate::process::MAX_MESSAGES
        );
    }

    #[test]
    fn send_maps_ipc_refusals_to_stable_codes() {
        let mut mem = Mem::with(b"hello");

        // No kernel current: nothing to derive the sender from.
        let mut idle = ProcessTable::new();
        idle.spawn(2).unwrap();
        assert_eq!(
            dispatch(&mut idle, call(3, [2, BASE, 5]), &mut mem),
            Err(SyscallError::NoCurrentProcess)
        );

        let mut table = table_with_current();
        assert_eq!(
            dispatch(&mut table, call(3, [99, BASE, 5]), &mut mem),
            Err(SyscallError::UnknownPid)
        );
        assert_eq!(
            dispatch(&mut table, call(3, [1, BASE, 5]), &mut mem),
            Err(SyscallError::SelfSend)
        );
        // Fill the receiver, then observe MailboxFull without mutation.
        for _ in 0..crate::process::MAX_MESSAGES {
            table.send_current(2, b"x").unwrap();
        }
        assert_eq!(
            dispatch(&mut table, call(3, [2, BASE, 5]), &mut mem),
            Err(SyscallError::MailboxFull)
        );
        assert_eq!(
            table.get(2).unwrap().mailbox_len(),
            crate::process::MAX_MESSAGES
        );
        // A terminated sender is refused by the ABI path, not just the
        // kernel primitive.
        let mut dead = ProcessTable::new();
        dead.spawn(1).unwrap();
        dead.spawn(2).unwrap();
        dead.set_current(1).unwrap();
        dead.get_mut(1).unwrap().terminate().unwrap();
        assert_eq!(
            dispatch(&mut dead, call(3, [2, BASE, 5]), &mut mem),
            Err(SyscallError::SenderTerminated)
        );
        assert_eq!(dead.get(2).unwrap().mailbox_len(), 0);
    }

    #[test]
    fn recv_copies_out_and_pops_after_success() {
        let mut table = table_with_current();
        let mut src = Mem::with(b"hello");
        assert_eq!(dispatch(&mut table, call(3, [2, BASE, 5]), &mut src), Ok(5));
        assert_eq!(table.get(2).unwrap().mailbox_len(), 1);

        // Receiver identity is the kernel binding, not a register.
        table.set_current(2).unwrap();
        let mut dst = Mem::buffer(8);
        assert_eq!(dispatch(&mut table, call(4, [BASE, 5, 0]), &mut dst), Ok(5));
        assert_eq!(&dst.bytes[..5], b"hello");
        assert_eq!(table.get(2).unwrap().mailbox_len(), 0);
        // The message is gone: a second receive sees an empty mailbox.
        assert_eq!(
            dispatch(&mut table, call(4, [BASE, 8, 0]), &mut dst),
            Err(SyscallError::MailboxEmpty)
        );
    }

    #[test]
    fn recv_retains_message_on_short_or_faulting_buffer() {
        let mut table = table_with_current();
        let mut src = Mem::with(b"hello");
        assert_eq!(dispatch(&mut table, call(3, [2, BASE, 5]), &mut src), Ok(5));
        table.set_current(2).unwrap();

        // Too small: refuse with a stable code and keep the message queued.
        let mut dst = Mem::buffer(8);
        assert_eq!(
            dispatch(&mut table, call(4, [BASE, 3, 0]), &mut dst),
            Err(SyscallError::BufferTooSmall)
        );
        assert_eq!(table.get(2).unwrap().mailbox_len(), 1);
        assert_eq!(&dst.bytes[..5], &[0, 0, 0, 0, 0]);

        // Faulting copy-out: also refused without consuming the message.
        let mut refusing = Mem::refusing(b"");
        assert_eq!(
            dispatch(&mut table, call(4, [BASE, 8, 0]), &mut refusing),
            Err(SyscallError::BadUserBuffer)
        );
        assert_eq!(table.get(2).unwrap().mailbox_len(), 1);

        // A retry with an adequate buffer succeeds and finally pops it.
        assert_eq!(dispatch(&mut table, call(4, [BASE, 8, 0]), &mut dst), Ok(5));
        assert_eq!(&dst.bytes[..5], b"hello");
        assert_eq!(table.get(2).unwrap().mailbox_len(), 0);
    }

    #[test]
    fn recv_refuses_bad_ranges_and_empty_mailbox_fail_closed() {
        let mut table = table_with_current();
        let mut dst = Mem::buffer(8);
        for (addr, cap, expected) in [
            (0u64, 1u64, SyscallError::BadUserBuffer),
            (USER_ADDRESS_TOP - 1, 2, SyscallError::BadUserBuffer),
            (USER_ADDRESS_TOP, 1, SyscallError::BadUserBuffer),
            (u64::MAX, 1, SyscallError::BadUserBuffer),
        ] {
            assert_eq!(
                dispatch(&mut table, call(4, [addr, cap, 0]), &mut dst),
                Err(expected),
                "probe addr={addr:#x} cap={cap}"
            );
        }
        // Valid range but nothing queued for the bound current.
        assert_eq!(
            dispatch(&mut table, call(4, [BASE, 8, 0]), &mut dst),
            Err(SyscallError::MailboxEmpty)
        );
        // No binding at all: nothing to receive for.
        let mut idle = ProcessTable::new();
        assert_eq!(
            dispatch(&mut idle, call(4, [BASE, 8, 0]), &mut dst),
            Err(SyscallError::NoCurrentProcess)
        );
    }

    #[test]
    fn exit_terminates_the_kernel_bound_current_only() {
        let mut table = table_with_current();
        let mut mem = Mem::with(b"");
        // Arguments are ignored: CPL3 cannot name a victim pid.
        assert_eq!(dispatch(&mut table, call(5, [2, 0, 0]), &mut mem), Ok(0));
        assert!(table.get(1).is_none());
        assert!(table.get(2).is_some());
        assert_eq!(table.current_pid(), None);
        assert_eq!(
            dispatch(&mut table, call(2, [0; 3]), &mut mem),
            Err(SyscallError::NoCurrentProcess)
        );
        // Exiting with no bound current is refused, not a silent no-op.
        assert_eq!(
            dispatch(&mut table, call(5, [0; 3]), &mut mem),
            Err(SyscallError::NoCurrentProcess)
        );
    }

    #[test]
    fn small_program_runs_entirely_through_dispatch() {
        // A small program executes a full documented loop through
        // `dispatch`: handshake, identity, send, then — after a scheduler
        // switch — receive and exit.
        let mut table = ProcessTable::new();
        table.spawn(1).unwrap();
        table.spawn(2).unwrap();
        table.set_current(1).unwrap();
        let mut mem = Mem::with(b"ping");

        assert_eq!(
            dispatch(&mut table, call(1, [0; 3]), &mut mem),
            Ok(SYSCALL_ABI_VERSION)
        );
        assert_eq!(dispatch(&mut table, call(2, [0; 3]), &mut mem), Ok(1));
        assert_eq!(dispatch(&mut table, call(3, [2, BASE, 4]), &mut mem), Ok(4));
        assert_eq!(
            dispatch(&mut table, call(999, [0; 3]), &mut mem),
            Err(SyscallError::UnknownSyscall)
        );

        // The scheduler switches to pid 2, which drains its inbox and exits.
        table.set_current(2).unwrap();
        let mut dst = Mem::buffer(4);
        assert_eq!(dispatch(&mut table, call(4, [BASE, 4, 0]), &mut dst), Ok(4));
        assert_eq!(&dst.bytes[..4], b"ping");
        assert_eq!(dispatch(&mut table, call(5, [0; 3]), &mut mem), Ok(0));
        assert!(table.get(2).is_none());
        assert_eq!(table.current_pid(), None);
        assert_eq!(
            dispatch(&mut table, call(2, [0; 3]), &mut mem),
            Err(SyscallError::NoCurrentProcess)
        );
    }

    /// Root values used by the entry tests (page aligned, distinct).
    const ROOT_1: u64 = 0x0000_0000_000A_0000;
    const ROOT_2: u64 = 0x0000_0000_000B_0000;

    fn table_with_roots() -> ProcessTable {
        let mut table = table_with_current();
        table.get_mut(1).unwrap().own_address_space(ROOT_1).unwrap();
        table.get_mut(2).unwrap().own_address_space(ROOT_2).unwrap();
        table
    }

    /// Host stand-in for the live interrupt-gate proof token (asm-free).
    fn irq_gate() -> IrqGuard {
        // SAFETY: `IrqGuard::enter` is a zero-cost proof token; host tests
        // never execute privileged instructions.
        unsafe { IrqGuard::enter() }
    }

    #[test]
    fn entry_opens_memory_from_the_current_root_only() {
        let mut table = table_with_roots();
        let gate = irq_gate();

        // Criterion (1): the per-call backend is keyed by the current
        // record's root, not by any argument the caller supplied.
        let mut seen = None;
        let outcome = enter(
            &mut table,
            call(3, [2, BASE, 5]),
            &gate,
            |space| {
                seen = Some(space.root());
                Mem::with(b"hello")
            },
            |_| true,
        );
        assert_eq!(outcome, EntryOutcome::Return(Ok(5)));
        assert_eq!(seen, Some(ROOT_1));
        assert_eq!(table.recv(2).unwrap().from(), 1);

        // A scheduler switch changes which root the entry opens; the call
        // site still carries no pid or root argument.
        table.set_current(2).unwrap();
        let mut seen = None;
        let outcome = enter(
            &mut table,
            call(3, [1, BASE, 5]),
            &gate,
            |space| {
                seen = Some(space.root());
                Mem::with(b"world")
            },
            |_| true,
        );
        assert_eq!(outcome, EntryOutcome::Return(Ok(5)));
        assert_eq!(seen, Some(ROOT_2));
        let message = table.recv(1).unwrap();
        assert_eq!(message.from(), 2);
        assert_eq!(message.bytes(), b"world");
    }

    #[test]
    fn entry_refuses_copy_calls_without_a_current_address_space() {
        let mut table = table_with_current();
        let gate = irq_gate();
        let mut opened = false;
        let outcome = enter(
            &mut table,
            call(3, [2, BASE, 5]),
            &gate,
            |_| {
                opened = true;
                Mem::with(b"x")
            },
            |_| true,
        );
        assert_eq!(
            outcome,
            EntryOutcome::Return(Err(SyscallError::AddressSpaceMissing))
        );
        assert!(!opened, "no root means no copy backend is opened");
        assert_eq!(table.get(2).unwrap().mailbox_len(), 0);

        // The handshake does not need an address space and still works.
        let outcome = enter(
            &mut table,
            call(1, [0; 3]),
            &gate,
            |_| {
                opened = true;
                Mem::with(b"")
            },
            |_| true,
        );
        assert_eq!(outcome, EntryOutcome::Return(Ok(SYSCALL_ABI_VERSION)));
        assert!(!opened);

        // No current process at all is refused before opening memory.
        let mut idle = ProcessTable::new();
        let outcome = enter(
            &mut idle,
            call(4, [BASE, 8, 0]),
            &gate,
            |_| {
                opened = true;
                Mem::buffer(8)
            },
            |_| true,
        );
        assert_eq!(
            outcome,
            EntryOutcome::Return(Err(SyscallError::NoCurrentProcess))
        );
        assert!(!opened);
    }

    #[test]
    fn entry_keeps_message_queued_when_copy_out_is_refused() {
        let mut table = table_with_roots();
        let gate = irq_gate();
        let outcome = enter(
            &mut table,
            call(3, [2, BASE, 5]),
            &gate,
            |_| Mem::with(b"hello"),
            |_| true,
        );
        assert_eq!(outcome, EntryOutcome::Return(Ok(5)));
        table.set_current(2).unwrap();

        // Criterion (2): a short destination leaves the message queued and the
        // stub returns an error instead of resuming as if it had delivered.
        let outcome = enter(
            &mut table,
            call(4, [BASE, 3, 0]),
            &gate,
            |_| Mem::buffer(8),
            |_| true,
        );
        assert_eq!(
            outcome,
            EntryOutcome::Return(Err(SyscallError::BufferTooSmall))
        );
        assert_eq!(table.get(2).unwrap().mailbox_len(), 1);

        // A faulting copy-out is refused the same way: queued, not resumed.
        let outcome = enter(
            &mut table,
            call(4, [BASE, 8, 0]),
            &gate,
            |_| Mem::refusing(b""),
            |_| true,
        );
        assert_eq!(
            outcome,
            EntryOutcome::Return(Err(SyscallError::BadUserBuffer))
        );
        assert_eq!(table.get(2).unwrap().mailbox_len(), 1);

        // Retry with a valid destination finally pops it.
        let outcome = enter(
            &mut table,
            call(4, [BASE, 8, 0]),
            &gate,
            |_| Mem::buffer(8),
            |_| true,
        );
        assert_eq!(outcome, EntryOutcome::Return(Ok(5)));
        assert_eq!(table.get(2).unwrap().mailbox_len(), 0);
    }

    #[test]
    fn entry_exit_switches_away_and_releases_owned_resources() {
        let mut table = table_with_current();
        let gate = irq_gate();
        let process = table.get_mut(1).unwrap();
        process.own_address_space(ROOT_1).unwrap();
        let frame = Resource::frame(0x0000_0000_0010_0000, 2).unwrap();
        process.register(frame).unwrap();

        // Criterion (3): Exit destroys the caller, releases its frames through
        // the allocator path, and never returns. The active page-table root is
        // withheld from `release` and handed back for a post-switch free.
        let mut released = Vec::new();
        let outcome = enter(
            &mut table,
            call(5, [2, 0, 0]),
            &gate,
            |_| Mem::with(b""),
            |resource| {
                released.push(resource.kind());
                true
            },
        );
        match outcome {
            EntryOutcome::SwitchAway(deferred) => {
                assert_eq!(deferred.page_table_root(), Some(ROOT_1));
                assert_eq!(deferred.leaked(), 0, "all inline releases were accepted");
                assert!(
                    deferred
                        .finish(|resource| matches!(
                            resource.kind(),
                            ResourceKind::PageTable { root } if root == ROOT_1
                        ))
                        .is_ok(),
                    "the deferred root is freed after the switch"
                );
            }
            other => panic!("expected switch-away, got {other:?}"),
        }
        assert!(table.get(1).is_none(), "the caller must not be resumed");
        assert_eq!(table.current_pid(), None);
        assert_eq!(released.len(), 1, "only the frame is released inline");
        assert!(matches!(
            released[0],
            ResourceKind::Frame { base, pages }
                if base == 0x0000_0000_0010_0000 && pages == 2
        ));

        // The destroyed process is unreachable afterwards.
        let outcome = enter(
            &mut table,
            call(2, [0; 3]),
            &gate,
            |_| Mem::with(b""),
            |_| true,
        );
        assert_eq!(
            outcome,
            EntryOutcome::Return(Err(SyscallError::NoCurrentProcess))
        );

        // A refused release still switches away: the record is already gone.
        let mut table = table_with_current();
        table
            .get_mut(1)
            .unwrap()
            .register(Resource::frame(0x0000_0000_0020_0000, 1).unwrap())
            .unwrap();
        let mut refused = false;
        let outcome = enter(
            &mut table,
            call(5, [0; 3]),
            &gate,
            |_| Mem::with(b""),
            |_resource| {
                refused = true;
                false
            },
        );
        match outcome {
            EntryOutcome::SwitchAway(deferred) => {
                assert_eq!(deferred.page_table_root(), None, "no root was owned");
                assert_eq!(
                    deferred.leaked(),
                    1,
                    "the refused frame is counted, never silently dropped"
                );
                let error = deferred
                    .finish(|_| true)
                    .expect_err("the leaked descriptor must fail closed");
                assert_eq!(error.leaked(), 1);
                assert!(!error.root_refused(), "there was no root to free");
            }
            other => panic!("expected switch-away, got {other:?}"),
        }
        assert!(refused);
        assert!(table.get(1).is_none());
    }

    #[test]
    fn entry_exit_defers_the_active_root_past_the_switch_away() {
        // REVIEW #936 finding 2 / #58(b): the active page-table root is the
        // frame still loaded in `CR3`, so `enter` must not route it through
        // the release callback. It is returned in `DeferredExit` and the stub
        // frees it only after loading the next address space, holding the IRQ
        // guard across that span. Non-root resources keep releasing inline.
        let mut table = table_with_current();
        let gate = irq_gate();
        let process = table.get_mut(1).unwrap();
        process.own_address_space(ROOT_1).unwrap();
        process
            .register(Resource::frame(0x0000_0000_0030_0000, 1).unwrap())
            .unwrap();

        let mut released: Vec<ResourceKind> = Vec::new();
        let outcome = enter(
            &mut table,
            call(5, [0; 3]),
            &gate,
            |_| Mem::with(b""),
            |resource| {
                released.push(resource.kind());
                true
            },
        );
        match outcome {
            EntryOutcome::SwitchAway(deferred) => {
                assert_eq!(deferred.page_table_root(), Some(ROOT_1));
                assert_eq!(deferred.leaked(), 0);
                assert!(
                    deferred.finish(|_| true).is_ok(),
                    "the deferred root frees after the switch"
                );
            }
            other => panic!("expected switch-away, got {other:?}"),
        }
        // The root never reached the callback; the frame still did.
        assert_eq!(released.len(), 1);
        assert!(matches!(
            released[0],
            ResourceKind::Frame { base, pages }
                if base == 0x0000_0000_0030_0000 && pages == 1
        ));
        assert!(table.current_pid().is_none());
    }

    #[test]
    fn entry_exit_on_a_destroyed_current_switches_away() {
        // REVIEW #928 HIGH: `terminate_with` clears the slot *before* it
        // returns `Err(IllegalTransition)` for an already-`Terminated` current.
        // Deciding by error kind would report `ExitFailed` and let the stub
        // resume a process that no longer exists. The record is gone, so the
        // only safe outcome is switch-away.
        let mut table = table_with_current();
        let gate = irq_gate();
        table.get_mut(1).unwrap().terminate().unwrap();
        assert!(table.get(1).is_some(), "in-place terminate keeps the slot");
        assert_eq!(table.current_pid(), Some(1));

        let mut released = false;
        let outcome = enter(
            &mut table,
            call(5, [0; 3]),
            &gate,
            |_| Mem::with(b""),
            |_resource| {
                released = true;
                true
            },
        );
        match outcome {
            EntryOutcome::SwitchAway(deferred) => {
                assert_eq!(deferred.page_table_root(), None);
                assert_eq!(deferred.leaked(), 0);
                assert!(deferred.finish(|_| true).is_ok());
            }
            other => panic!("expected switch-away, got {other:?}"),
        }
        assert!(table.get(1).is_none(), "the destroyed record must be gone");
        assert_eq!(table.current_pid(), None);
        // An already-terminal process owns no cleanup work, so no release is
        // expected: the record still must not be resumed.
        assert!(!released);
    }

    /// Recording fake of the live CPL3 stub (REVIEW #952 finding 2).
    ///
    /// It threads the same [`IrqGuard`] through [`enter`] and
    /// [`complete_switch_away`] and records every observable side effect, so a
    /// test can assert the only legal order: load the next `CR3` **before** any
    /// post-switch free, then `finish`, then `idle` on `Err`. The guard
    /// lifetime itself is a call-site convention (`IrqGuard` is a `Copy`
    /// token); this fake keeps the token borrowed across both calls, which is
    /// the shape the live stub must copy.
    fn recording_stub(
        table: &mut ProcessTable,
        gate: &IrqGuard,
        events: &std::cell::RefCell<Vec<&'static str>>,
        idle_slot: &std::cell::RefCell<Option<CleanupIncomplete>>,
        inline_accept: bool,
        root_accept: bool,
    ) {
        let outcome = enter(
            table,
            call(5, [0; 3]),
            gate,
            |_| Mem::with(b""),
            |resource| {
                events.borrow_mut().push(match resource.kind() {
                    ResourceKind::PageTable { .. } => "inline:root",
                    ResourceKind::Frame { .. } => "inline:frame",
                });
                inline_accept
            },
        );
        match outcome {
            EntryOutcome::SwitchAway(deferred) => complete_switch_away(
                deferred,
                gate,
                || events.borrow_mut().push("cr3"),
                |resource| {
                    events.borrow_mut().push(match resource.kind() {
                        ResourceKind::PageTable { .. } => "free:root",
                        ResourceKind::Frame { .. } => "free:frame",
                    });
                    root_accept
                },
                |incomplete| {
                    events.borrow_mut().push("idle");
                    *idle_slot.borrow_mut() = Some(incomplete);
                    panic!("idle reached");
                },
            ),
            other => panic!("expected switch-away, got {other:?}"),
        }
    }

    fn run_recording_stub(
        table: &mut ProcessTable,
        inline_accept: bool,
        root_accept: bool,
    ) -> (Vec<&'static str>, Option<CleanupIncomplete>) {
        let gate = irq_gate();
        let events = std::cell::RefCell::new(Vec::new());
        let idle_slot = std::cell::RefCell::new(None);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            recording_stub(
                table,
                &gate,
                &events,
                &idle_slot,
                inline_accept,
                root_accept,
            );
        }));
        let idle = idle_slot.into_inner();
        match result {
            Ok(()) => assert!(idle.is_none(), "the clean path must not idle"),
            Err(_) => assert!(idle.is_some(), "only idle may panic"),
        }
        (events.into_inner(), idle)
    }

    #[test]
    fn recording_stub_pins_cr3_before_finish_then_idle_on_err() {
        // REVIEW #952 finding 2: `finish` cannot see the `CR3` load or the
        // guard lifetime, so this ordering test is the executable gate for the
        // live stub. It covers the shapes the type system cannot: binding
        // `SwitchAway(_)` and dropping it is legal Rust, and `#[must_use]`
        // only catches discarding the whole outcome.
        //
        // (1) Clean exit: the frame frees inline during `enter`; the withheld
        // root frees only after the `CR3` load, and nothing idles.
        let mut table = table_with_current();
        let process = table.get_mut(1).unwrap();
        process.own_address_space(ROOT_1).unwrap();
        process
            .register(Resource::frame(0x0000_0000_0050_0000, 1).unwrap())
            .unwrap();
        let (events, idle) = run_recording_stub(&mut table, true, true);
        assert_eq!(
            events,
            std::vec!["inline:frame", "cr3", "free:root"],
            "root free must come after the CR3 load"
        );
        assert!(idle.is_none(), "a clean shutdown must not idle");
        assert!(table.get(1).is_none());

        // (2) Refused post-switch root free: the free is attempted only after
        // the `CR3` load, then the stub idles instead of resuming.
        let mut table = table_with_current();
        table.get_mut(1).unwrap().own_address_space(ROOT_1).unwrap();
        let (events, idle) = run_recording_stub(&mut table, true, false);
        assert_eq!(events, std::vec!["cr3", "free:root", "idle"]);
        let idle = idle.expect("a refused root free must idle");
        assert!(idle.root_refused());
        assert_eq!(idle.leaked(), 0);

        // (3) Leaked inline release: no root is owned, so no free runs, but
        // the stub still loads the next `CR3` first and then idles.
        let mut table = table_with_current();
        table
            .get_mut(1)
            .unwrap()
            .register(Resource::frame(0x0000_0000_0060_0000, 1).unwrap())
            .unwrap();
        let (events, idle) = run_recording_stub(&mut table, false, true);
        assert_eq!(events, std::vec!["inline:frame", "cr3", "idle"]);
        let idle = idle.expect("a leaked inline release must idle");
        assert_eq!(idle.leaked(), 1);
        assert!(!idle.root_refused());
    }

    #[test]
    fn finish_folds_leaks_and_root_refusal_into_one_must_use_result() {
        // #58(c) / REVIEW #947 / #950: two failure signals used to be
        // independent (`leaked()` and a plain `bool`). `finish` is the single
        // consuming path and reports both, so a stub cannot accept the root
        // free while a refused inline release is still outstanding.
        let mut table = table_with_current();
        let gate = irq_gate();
        let process = table.get_mut(1).unwrap();
        process.own_address_space(ROOT_1).unwrap();
        process
            .register(Resource::frame(0x0000_0000_0040_0000, 1).unwrap())
            .unwrap();

        // (1) Inline release refused, root free accepted: still incomplete.
        let outcome = enter(
            &mut table,
            call(5, [0; 3]),
            &gate,
            |_| Mem::with(b""),
            |_resource| false,
        );
        match outcome {
            EntryOutcome::SwitchAway(deferred) => {
                assert_eq!(deferred.leaked(), 1, "refused inline release is counted");
                assert_eq!(deferred.page_table_root(), Some(ROOT_1));
                let error = deferred
                    .finish(|_resource| true)
                    .expect_err("a leaked descriptor must not report a clean exit");
                assert_eq!(error.leaked(), 1);
                assert!(
                    !error.root_refused(),
                    "the root itself was accepted, but the leak still fails closed"
                );
            }
            other => panic!("expected switch-away, got {other:?}"),
        }
        assert!(table.get(1).is_none());

        // (2) Clean drain, post-switch root free refused: also incomplete.
        let mut table = table_with_current();
        table.get_mut(1).unwrap().own_address_space(ROOT_1).unwrap();
        let outcome = enter(
            &mut table,
            call(5, [0; 3]),
            &gate,
            |_| Mem::with(b""),
            |_resource| true,
        );
        match outcome {
            EntryOutcome::SwitchAway(deferred) => {
                assert_eq!(deferred.leaked(), 0);
                let error = deferred
                    .finish(|_resource| false)
                    .expect_err("a refused root free is reported, never silently dropped");
                assert_eq!(error.leaked(), 0);
                assert!(error.root_refused());
            }
            other => panic!("expected switch-away, got {other:?}"),
        }
        assert!(table.get(1).is_none());
    }

    /// Fake physical frames for a four-level chain. Distinct 4 KiB bases so a
    /// lookup mix-up lands on the wrong table instead of silently working.
    const FAKE_ROOT: u64 = 0x0000_0000_0001_0000;
    const FAKE_PDPT: u64 = 0x0000_0000_0001_1000;
    const FAKE_PD: u64 = 0x0000_0000_0001_2000;
    const FAKE_PT: u64 = 0x0000_0000_0001_3000;
    const FAKE_PAGE: u64 = 0x0000_0000_0001_4000;
    /// 2 MiB-aligned base for a `PS` leaf at level 1.
    const FAKE_LARGE: u64 = 0x0000_0000_0020_0000;

    /// Build one user chain from `BASE` whose first `pages` 4 KiB leaves map
    /// consecutive frames starting at [`FAKE_PAGE`]. Upper levels carry
    /// `PRESENT | WRITABLE | USER`; the leaf carries `leaf_flags`.
    fn fake_tables(leaf_flags: PageFlags, pages: usize) -> std::vec::Vec<[u64; 512]> {
        let mut tables = std::vec![[0u64; 512]; 5];
        let idx = |level| page_table_index(BASE, level).unwrap() as usize;
        let link = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER;
        tables[0][idx(3)] = pte_encode(FAKE_PDPT, link);
        tables[1][idx(2)] = pte_encode(FAKE_PD, link);
        tables[2][idx(1)] = pte_encode(FAKE_PT, link);
        let mut i = 0usize;
        while i < pages {
            tables[3][idx(0) + i] = pte_encode(FAKE_PAGE + (i as u64 * PAGE_SIZE), leaf_flags);
            i += 1;
        }
        tables
    }

    /// Host stand-in for the guest `phys_to_table_ptr`: FAKE_ROOT is table 0.
    fn fake_lookup<'a>(tables: &'a [[u64; 512]]) -> impl Fn(u64) -> Option<&'a [u64; 512]> + 'a {
        move |phys| {
            let index = phys.checked_sub(FAKE_ROOT)? / PAGE_SIZE;
            tables.get(index as usize).map(|table| table as &[u64; 512])
        }
    }

    #[test]
    fn copy_from_user_walks_across_a_page_boundary() {
        let tables = fake_tables(PageFlags::PRESENT | PageFlags::USER, 2);
        let lookup = fake_lookup(&tables);
        let mut ram = std::vec![0u8; 2 * PAGE_SIZE as usize];
        for (i, byte) in ram.iter_mut().enumerate() {
            *byte = (i & 0xff) as u8;
        }
        let mut read = |phys: u64, dst: &mut [u8]| {
            let Some(start) = phys.checked_sub(FAKE_PAGE) else {
                return false;
            };
            let start = start as usize;
            match ram.get(start..start + dst.len()) {
                Some(src) => {
                    dst.copy_from_slice(src);
                    true
                }
                None => false,
            }
        };
        // Four bytes before the page break, four after: the walker must
        // re-walk and translate both leaves rather than reading one page.
        let start = BASE + PAGE_SIZE - 4;
        let mut out = [0u8; 8];
        assert!(copy_from_user(
            FAKE_ROOT, start, &mut out, &lookup, &mut read
        ));
        let ram_start = PAGE_SIZE as usize - 4;
        assert_eq!(&out[..], &ram[ram_start..ram_start + 8]);
        assert_eq!(&out[..4], &[0xfc, 0xfd, 0xfe, 0xff]);
        assert_eq!(&out[4..], &[0x00, 0x01, 0x02, 0x03]);
    }

    /// REVIEW #1016 chunk-split pin (S11 slice3v): copy-out must re-walk each
    /// page and translate the second leaf, not reuse the first leaf's frame.
    /// A wrong translation here would land `pong!`-style payloads in the
    /// wrong physical frame while still returning the full length.
    #[test]
    fn copy_to_user_walks_across_a_page_boundary() {
        let writable = PageFlags::PRESENT | PageFlags::USER | PageFlags::WRITABLE;
        let tables = fake_tables(writable, 2);
        let lookup = fake_lookup(&tables);
        let mut ram = std::vec![0u8; 2 * PAGE_SIZE as usize];
        let mut write = |phys: u64, src: &[u8]| {
            let Some(start) = phys.checked_sub(FAKE_PAGE) else {
                return false;
            };
            let start = start as usize;
            match ram.get_mut(start..start + src.len()) {
                Some(dst) => {
                    dst.copy_from_slice(src);
                    true
                }
                None => false,
            }
        };
        // Four bytes before the page break, four after: the walker must write
        // to both physical frames with the correct per-page offset.
        let start = BASE + PAGE_SIZE - 4;
        assert!(copy_to_user(
            FAKE_ROOT,
            start,
            b"01234567",
            &lookup,
            &mut write
        ));
        let ram_start = PAGE_SIZE as usize - 4;
        assert_eq!(&ram[ram_start..ram_start + 8], b"01234567");
        assert_eq!(&ram[ram_start..PAGE_SIZE as usize], b"0123");
        assert_eq!(&ram[PAGE_SIZE as usize..PAGE_SIZE as usize + 4], b"4567");
    }

    /// REVIEW #1018 finding 3: the guest data callbacks must refuse physical
    /// frame 0 (a legal allocator result) before dereferencing it. `false` is
    /// the fail-closed direction, mirroring `identity_table_ptr`'s null refusal.
    #[test]
    fn guest_frame_ok_refuses_null_frame() {
        assert!(!guest_frame_ok(0));
        assert!(guest_frame_ok(1));
        assert!(guest_frame_ok(0x1000));
    }

    #[test]
    fn copy_from_user_refuses_supervisor_and_missing_leaves() {
        let start = BASE;
        let mut read = |_phys: u64, dst: &mut [u8]| {
            dst.fill(0xAA);
            true
        };
        let mut out = [0u8; 4];

        // A supervisor leaf (`USER` clear) must never be copied on behalf of
        // CPL3, even though the walk itself succeeds.
        let supervisor = fake_tables(PageFlags::PRESENT | PageFlags::WRITABLE, 1);
        let lookup = fake_lookup(&supervisor);
        assert!(!copy_from_user(
            FAKE_ROOT, start, &mut out, &lookup, &mut read
        ));
        assert_eq!(out, [0; 4], "no byte is taken from a refused page");

        // A cleared leaf is refused, and so is a missing upper table.
        let mut missing = fake_tables(PageFlags::PRESENT | PageFlags::USER, 1);
        missing[3][page_table_index(BASE, 0).unwrap() as usize] = 0;
        let lookup = fake_lookup(&missing);
        assert!(!copy_from_user(
            FAKE_ROOT, start, &mut out, &lookup, &mut read
        ));

        let mut no_root = fake_tables(PageFlags::PRESENT | PageFlags::USER, 1);
        no_root[0] = [0u64; 512];
        let lookup = fake_lookup(&no_root);
        assert!(!copy_from_user(
            FAKE_ROOT, start, &mut out, &lookup, &mut read
        ));

        // An unmapped root is refused outright.
        let lookup = fake_lookup(&no_root);
        assert!(!copy_from_user(
            FAKE_ROOT + PAGE_SIZE,
            start,
            &mut out,
            &lookup,
            &mut read
        ));
    }

    /// REVIEW #1011 finding (S11 slice3u follow-up): hardware requires `USER`
    /// in every paging-structure entry, and ANDs `WRITABLE` for writes. The
    /// copy backend must enforce that locally, not trust the builder chain.
    #[test]
    fn copy_refuses_when_an_upper_level_drops_user_or_write() {
        let start = BASE;
        let mut read = |_phys: u64, dst: &mut [u8]| {
            dst.fill(0xAA);
            true
        };
        let mut out = [0u8; 4];
        let idx3 = page_table_index(BASE, 3).unwrap() as usize;
        let idx2 = page_table_index(BASE, 2).unwrap() as usize;
        let idx1 = page_table_index(BASE, 1).unwrap() as usize;

        // Upper levels lack USER (hardware would deny a CPL3 access), but the
        // leaf keeps USER so a leaf-only gate would copy. The all-level walk
        // must refuse before delivering any byte.
        let mut no_user = fake_tables(PageFlags::PRESENT | PageFlags::USER, 1);
        let supervisor = PageFlags::PRESENT | PageFlags::WRITABLE;
        no_user[0][idx3] = pte_encode(FAKE_PDPT, supervisor);
        no_user[1][idx2] = pte_encode(FAKE_PD, supervisor);
        no_user[2][idx1] = pte_encode(FAKE_PT, supervisor);
        {
            let lookup = fake_lookup(&no_user);
            assert!(!copy_from_user(
                FAKE_ROOT, start, &mut out, &lookup, &mut read
            ));
        }
        assert_eq!(out, [0; 4], "no byte is taken from a refused page");

        // Copy-out needs WRITABLE at every level: strip it from one upper
        // entry while the leaf stays writable and user. The write closure must
        // never run.
        let mut read_only_upper = fake_tables(
            PageFlags::PRESENT | PageFlags::USER | PageFlags::WRITABLE,
            1,
        );
        read_only_upper[2][idx1] = pte_encode(FAKE_PT, PageFlags::PRESENT | PageFlags::USER);
        let lookup = fake_lookup(&read_only_upper);
        let mut write = |_phys: u64, _src: &[u8]| -> bool {
            panic!("a read-only upper level must refuse before touching memory")
        };
        assert!(!copy_to_user(
            FAKE_ROOT, start, b"ping", &lookup, &mut write
        ));
    }

    #[test]
    fn copy_to_user_requires_a_writable_leaf() {
        let mut ram = std::vec![0u8; PAGE_SIZE as usize];

        // Present + USER but read-only: the supervisor must not bypass the
        // write permission the process itself lacks.
        let read_only = fake_tables(PageFlags::PRESENT | PageFlags::USER, 1);
        {
            let lookup = fake_lookup(&read_only);
            let mut write = |phys: u64, src: &[u8]| {
                let Some(start) = phys.checked_sub(FAKE_PAGE) else {
                    return false;
                };
                let start = start as usize;
                match ram.get_mut(start..start + src.len()) {
                    Some(dst) => {
                        dst.copy_from_slice(src);
                        true
                    }
                    None => false,
                }
            };
            assert!(!copy_to_user(FAKE_ROOT, BASE, b"nope", &lookup, &mut write));
        }
        assert_eq!(&ram[..4], [0, 0, 0, 0]);

        let writable = fake_tables(
            PageFlags::PRESENT | PageFlags::USER | PageFlags::WRITABLE,
            1,
        );
        {
            let lookup = fake_lookup(&writable);
            let mut write = |phys: u64, src: &[u8]| {
                let Some(start) = phys.checked_sub(FAKE_PAGE) else {
                    return false;
                };
                let start = start as usize;
                match ram.get_mut(start..start + src.len()) {
                    Some(dst) => {
                        dst.copy_from_slice(src);
                        true
                    }
                    None => false,
                }
            };
            assert!(copy_to_user(FAKE_ROOT, BASE, b"ping", &lookup, &mut write));
        }
        assert_eq!(&ram[..4], b"ping");
    }

    #[test]
    fn copy_from_user_applies_large_page_offset() {
        let mut tables = fake_tables(PageFlags::PRESENT | PageFlags::USER, 1);
        // Replace the level-1 link with a 2 MiB `PS` leaf; the walker stops
        // there and must apply the in-large-page offset, not the 4 KiB one.
        tables[2][page_table_index(BASE, 1).unwrap() as usize] =
            pte_encode(FAKE_LARGE, PageFlags::PRESENT | PageFlags::USER) | PTE_PS_BIT;
        let lookup = fake_lookup(&tables);
        let offset = 0x1234u64;
        let mut seen = None;
        let mut read = |phys: u64, dst: &mut [u8]| {
            seen = Some(phys);
            dst.fill(0x5A);
            true
        };
        let mut out = [0u8; 4];
        assert!(copy_from_user(
            FAKE_ROOT,
            BASE + offset,
            &mut out,
            &lookup,
            &mut read
        ));
        assert_eq!(seen, Some(FAKE_LARGE + offset));
    }

    #[test]
    fn zero_length_copy_never_walks() {
        let lookup = |_phys: u64| None::<&[u64; 512]>;
        let mut read = |_phys: u64, _dst: &mut [u8]| -> bool {
            panic!("zero-length copy must not touch physical memory")
        };
        let mut empty = [0u8; 0];
        assert!(copy_from_user(
            FAKE_ROOT, BASE, &mut empty, &lookup, &mut read
        ));
        let mut write = |_phys: u64, _src: &[u8]| -> bool {
            panic!("zero-length copy must not touch physical memory")
        };
        assert!(copy_to_user(FAKE_ROOT, BASE, b"", &lookup, &mut write));
    }
}
