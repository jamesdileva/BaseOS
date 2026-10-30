//! S11 slice 1 — syscall ABI skeleton (host-testable, no live gate wired).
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
//! - [`SyscallNumber::Recv`] �?" `(buf, cap)`; the message is copied out
//!   through [`UserMemory::write`] and popped **only** after a full copy. A
//!   too-small or faulting destination leaves the message queued and returns
//!   a stable error, so no delivery is ever silently lost.
//! - [`SyscallNumber::Exit`] �?" terminates the kernel-bound current process
//!   (there is no user pid argument), so CPL3 cannot exit another process.
//!
//! The live CPL3 entry (`int`/`syscall` gate + user-code mapping) is still
//! owed from S09; this module is pure dispatch so it runs under host tests and
//! stays byte-identical in the guest until that gate lands.

use crate::process::{IpcError, ProcessState, ProcessTable, RecvError, MAX_MESSAGE_BYTES};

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
    /// Terminate the kernel-bound current process (no arguments). Returns 0.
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

/// Copy-in access to the calling process's address space.
///
/// The live entry stub will implement this with an SMAP-aware copy that
/// faults closed; host tests back it with a bounded byte map. Returning
/// `false` must mean "nothing was copied" so dispatch can refuse without a
/// partial delivery.
pub trait UserMemory {
    /// Copy `dst.len()` bytes from `addr` into `dst`. All-or-nothing.
    fn read(&mut self, addr: u64, dst: &mut [u8]) -> bool;

    /// Copy `src` to `addr`. All-or-nothing: returning `false` must mean
    /// "nothing was written" so a refused receive can retain its message.
    fn write(&mut self, addr: u64, src: &[u8]) -> bool;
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
/// `Send`, and only after the range validates, so a hostile pointer cannot
/// partially deliver a message.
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
    use std::vec::Vec;

    const BASE: u64 = 0x0000_0000_4000_0000;

    /// Bounded host stand-in for user memory at `BASE`.
    struct Mem {
        bytes: Vec<u8>,
        refuse: bool,
    }

    impl Mem {
        fn with(bytes: &[u8]) -> Self {
            Self {
                bytes: bytes.to_vec(),
                refuse: false,
            }
        }

        fn refusing(bytes: &[u8]) -> Self {
            Self {
                bytes: bytes.to_vec(),
                refuse: true,
            }
        }

        fn buffer(cap: usize) -> Self {
            Self {
                bytes: std::vec![0u8; cap],
                refuse: false,
            }
        }
    }

    impl UserMemory for Mem {
        fn read(&mut self, addr: u64, dst: &mut [u8]) -> bool {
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
        ];
        assert_eq!(SyscallError::UnknownSyscall.code(), -1);
        assert_eq!(SyscallError::BufferTooSmall.code(), -11);
        assert_eq!(SyscallError::ExitFailed.code(), -12);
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
}
