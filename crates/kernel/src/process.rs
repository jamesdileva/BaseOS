//! S10 slice 1 — process abstraction skeleton (host-testable, data only).
//!
//! No live spawn/switch is wired into the guest this slice: the module pins
//! the process contract the later lifecycle/IPC slices consume, so bad pids,
//! illegal transitions, and corrupt resource descriptors fail closed on the
//! host instead of surfacing as a live kernel fault.
//!
//! Failure model (fail-closed, never panics):
//! - `pid == 0` → `InvalidPid` (0 is the reserved null-process sentinel).
//! - Duplicate pid on spawn → `DuplicatePid` (existing record untouched).
//! - Spawn into a full table → `TableFull` (existing records untouched).
//! - `Ready`/`Running` → `Terminated` only; `Terminated` terminal
//!   (`start`/`terminate` on it → `IllegalTransition`, no mutation).
//! - Bad frame/table resource (null, zero pages, unaligned, overflow) →
//!   `InvalidResource` (never recorded).
//! - Unknown pid on terminate → `UnknownPid` (no mutation).
//!
//! Resource ownership stub: a process only *records* descriptors handed out
//! by the allocator-owned page-table/CR3 discipline (S09 #42); `Resource::
//! frame`/`page_table` validate the descriptor shape but never touch firmware
//! page tables. A process owns at most one address-space root; the invariant
//! is enforced in [`HandleTable::insert`], so both `register` and
//! `own_address_space` refuse a second root (`AddressSpaceExists`) without
//! mutation. Termination clears only that process's handle table — the cheap
//! disconfirm is a two-process test asserting the survivor's handles and
//! frames are untouched.
//!
//! Slice 3 adds the allocator-owned cleanup path: [`Process::terminate_with`]
//! drains the owned descriptors through a caller-supplied releaser, so a
//! terminate returns its frames and page-table root exactly once and a
//! refused release surfaces as [`ProcessError::ReleaseFailed`] rather than a
//! silent leak. Release stays a callback because this module must not depend
//! on the frame allocator (no_std, host-testable in isolation). A releaser
//! returning `false` must retain the descriptor it was handed (see
//! [`HandleTable::drain_with`]); the error itself does not carry it back.
//!
//! Slice 4 adds bounded IPC: [`ProcessTable::send`] copies at most
//! [`MAX_MESSAGE_BYTES`] into the receiver's kernel-owned [`Mailbox`] (up to
//! [`MAX_MESSAGES`] queued), and [`ProcessTable::recv`] pops FIFO. IPC moves
//! bytes only — never a [`Resource`] descriptor — so one frame base can never
//! appear in two handle tables; unknown/terminated/self/full/oversized sends
//! fail closed without delivery.

/// Reserved null-process sentinel: pid 0 can never name a live process.
pub const NULL_PID: u64 = 0;

/// Page size used by resource validation (matches the kernel 4 KiB frames).
pub const PAGE_SIZE: u64 = 4096;

/// Maximum process records in a [`ProcessTable`].
pub const MAX_PROCESSES: usize = 16;

/// Maximum owned handles per process.
pub const MAX_HANDLES: usize = 16;

/// Maximum queued messages per process mailbox (bounded IPC backlog).
pub const MAX_MESSAGES: usize = 4;

/// Maximum IPC payload bytes per message.
pub const MAX_MESSAGE_BYTES: usize = 32;

/// Process lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessState {
    /// Created, never started.
    Ready,
    /// Currently running.
    Running,
    /// Terminated (terminal state; resources already released).
    Terminated,
}

/// Validation / lifecycle failure (no mutation on refuse).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessError {
    /// Bad pid (0 is the reserved null-process sentinel).
    InvalidPid,
    /// No process with that pid in the table.
    UnknownPid,
    /// Pid already present in the table.
    DuplicatePid,
    /// Process table is full.
    TableFull,
    /// Transition not legal from the current state.
    IllegalTransition,
    /// Handle table is full.
    HandleTableFull,
    /// Resource descriptor is null, degenerate, unaligned, or overflowing.
    InvalidResource,
    /// Process already owns an address-space root.
    AddressSpaceExists,
    /// At least one owned descriptor could not be returned to its owner
    /// during termination cleanup (the process is still terminated and its
    /// handle table cleared — the caller must treat cleanup as failed).
    ReleaseFailed,
}

/// Bounded IPC failure (no mutation / no delivery on refuse).
///
/// Canonical dead-process result at the table boundary is [`UnknownPid`]:
/// `ProcessTable::terminate[_with]` removes the record, so a dead pid is
/// indistinguishable from a never-spawned one. The `*Terminated` variants
/// only describe an in-place `Process::terminate` record that is still in
/// the table; the S11 ABI should observe `UnknownPid` because it terminates
/// through the table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpcError {
    /// Sender or receiver pid is not in the table.
    UnknownPid,
    /// No kernel-current process is bound for sender identity.
    NoCurrentProcess,
    /// Sender is already terminated.
    SenderTerminated,
    /// Receiver is already terminated.
    ReceiverTerminated,
    /// A process cannot send to itself.
    SelfSend,
    /// Receiver mailbox already holds [`MAX_MESSAGES`] messages.
    MailboxFull,
    /// Receiver mailbox holds no message.
    MailboxEmpty,
    /// Payload exceeds [`MAX_MESSAGE_BYTES`].
    MessageTooLarge,
}

/// Why a fail-closed receive stopped before mutating the mailbox.
///
/// `Ipc` is a routing/state refusal (no current process, empty mailbox, …);
/// `CopyOut` carries the caller's own copy-out refusal (a short or faulting
/// user buffer). The queued message is retained in both cases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecvError<E> {
    /// Receive could not start; no message was examined or removed.
    Ipc(IpcError),
    /// The head message was copied out or validated unsuccessfully; it stays
    /// queued for a later, larger or non-faulting destination.
    CopyOut(E),
}

/// One copied IPC message (kernel-owned bytes, never a resource descriptor).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Message {
    from: u64,
    len: usize,
    bytes: [u8; MAX_MESSAGE_BYTES],
}

impl Message {
    fn new(from: u64, payload: &[u8]) -> Self {
        let mut bytes = [0u8; MAX_MESSAGE_BYTES];
        let mut i = 0;
        while i < payload.len() {
            bytes[i] = payload[i];
            i += 1;
        }
        Self {
            from,
            len: payload.len(),
            bytes,
        }
    }

    /// Sender pid.
    pub const fn from(&self) -> u64 {
        self.from
    }

    /// Payload length in bytes.
    pub const fn len(&self) -> usize {
        self.len
    }

    /// True when the message carries no payload.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Delivered payload bytes.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

/// Fixed-capacity FIFO mailbox owned by one process record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Mailbox {
    slots: [Option<Message>; MAX_MESSAGES],
    len: usize,
}

impl Mailbox {
    const fn new() -> Self {
        Self {
            slots: [None; MAX_MESSAGES],
            len: 0,
        }
    }

    const fn len(&self) -> usize {
        self.len
    }

    /// Oldest queued message without removing it.
    fn peek(&self) -> Option<Message> {
        if self.len == 0 {
            return None;
        }
        self.slots[0]
    }

    fn push(&mut self, message: Message) -> Result<(), IpcError> {
        if self.len >= MAX_MESSAGES {
            return Err(IpcError::MailboxFull);
        }
        self.slots[self.len] = Some(message);
        self.len += 1;
        Ok(())
    }

    fn pop(&mut self) -> Option<Message> {
        if self.len == 0 {
            return None;
        }
        let message = self.slots[0];
        let mut i = 0;
        while i + 1 < self.len {
            self.slots[i] = self.slots[i + 1];
            i += 1;
        }
        self.slots[self.len - 1] = None;
        self.len -= 1;
        message
    }
}

/// Kind of resource a process currently owns (descriptor stub only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceKind {
    /// Allocator-owned frame run starting at `base`, `pages` long.
    Frame {
        /// First frame base (page aligned).
        base: u64,
        /// Run length in 4 KiB pages.
        pages: u64,
    },
    /// Allocator-owned page-table root frame.
    PageTable {
        /// Root frame address (page aligned).
        root: u64,
    },
}

/// One owned-resource descriptor recorded in a process handle table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resource {
    kind: ResourceKind,
}

impl Resource {
    /// Validate and record an allocator-owned frame run. Rejects null base,
    /// zero pages, unaligned base, and `base + pages * PAGE_SIZE` overflow.
    pub fn frame(base: u64, pages: u64) -> Result<Self, ProcessError> {
        if base == NULL_PID || pages == 0 || !base.is_multiple_of(PAGE_SIZE) {
            return Err(ProcessError::InvalidResource);
        }
        let bytes = pages
            .checked_mul(PAGE_SIZE)
            .ok_or(ProcessError::InvalidResource)?;
        base.checked_add(bytes)
            .ok_or(ProcessError::InvalidResource)?;
        Ok(Self {
            kind: ResourceKind::Frame { base, pages },
        })
    }

    /// Validate and record an allocator-owned page-table root frame.
    /// Rejects a null or unaligned root.
    pub fn page_table(root: u64) -> Result<Self, ProcessError> {
        if root == NULL_PID || !root.is_multiple_of(PAGE_SIZE) {
            return Err(ProcessError::InvalidResource);
        }
        Ok(Self {
            kind: ResourceKind::PageTable { root },
        })
    }

    /// The recorded resource kind.
    pub const fn kind(&self) -> ResourceKind {
        self.kind
    }

    /// Frame pages held by this descriptor (0 for a page-table root).
    pub const fn pages(&self) -> u64 {
        match self.kind {
            ResourceKind::Frame { pages, .. } => pages,
            ResourceKind::PageTable { .. } => 0,
        }
    }
}

/// Small index into a process handle table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandleId(usize);

impl HandleId {
    /// Slot index in the owning process's handle table.
    pub const fn index(self) -> usize {
        self.0
    }
}

/// Fixed-capacity owned-resource table (no allocator, no_std-clean).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandleTable {
    slots: [Option<Resource>; MAX_HANDLES],
    len: usize,
}

impl HandleTable {
    /// Empty handle table.
    pub const fn new() -> Self {
        Self {
            slots: [None; MAX_HANDLES],
            len: 0,
        }
    }

    /// Number of recorded handles.
    pub const fn len(&self) -> usize {
        self.len
    }

    /// True when no resources are recorded.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Record a resource. Fails closed when the table is full or when the
    /// resource is a second page-table root (`AddressSpaceExists`), so every
    /// insert path — `Process::register` and `Process::own_address_space`
    /// alike — enforces the single-address-space invariant without mutation.
    pub fn insert(&mut self, resource: Resource) -> Result<HandleId, ProcessError> {
        if self.len >= MAX_HANDLES {
            return Err(ProcessError::HandleTableFull);
        }
        if matches!(resource.kind, ResourceKind::PageTable { .. })
            && self.page_table_root().is_some()
        {
            return Err(ProcessError::AddressSpaceExists);
        }
        let mut i = 0;
        while i < MAX_HANDLES {
            if self.slots[i].is_none() {
                self.slots[i] = Some(resource);
                self.len += 1;
                return Ok(HandleId(i));
            }
            i += 1;
        }
        Err(ProcessError::HandleTableFull)
    }

    /// Look up a recorded handle.
    pub fn get(&self, id: HandleId) -> Option<Resource> {
        self.slots.get(id.0).copied().flatten()
    }

    /// Drop every handle, returning how many were released.
    pub fn clear(&mut self) -> u64 {
        let released = self.len as u64;
        self.slots = [None; MAX_HANDLES];
        self.len = 0;
        released
    }

    /// Drain every recorded handle through `release`, returning
    /// `(released, failed)` where `failed` counts descriptors whose
    /// `release` returned `false`. The table ends empty either way, so a
    /// failed release is reported to the caller, never silently retried.
    ///
    /// Contract: `release` receives ownership of the descriptor on both
    /// outcomes. Returning `false` must mean the releaser *retained* the
    /// resource for later recovery; this table cannot recover it afterwards
    /// (the slot is cleared), so a releaser that drops on `false` leaks.
    pub fn drain_with(&mut self, mut release: impl FnMut(Resource) -> bool) -> (u64, u64) {
        let mut released = 0u64;
        let mut failed = 0u64;
        let mut i = 0;
        while i < MAX_HANDLES {
            if let Some(resource) = self.slots[i].take() {
                if release(resource) {
                    released += 1;
                } else {
                    failed += 1;
                }
            }
            i += 1;
        }
        self.len = 0;
        (released, failed)
    }

    /// First recorded page-table root (the process address space), if any.
    pub fn page_table_root(&self) -> Option<u64> {
        let mut i = 0;
        while i < MAX_HANDLES {
            if let Some(Resource {
                kind: ResourceKind::PageTable { root },
            }) = self.slots[i]
            {
                return Some(root);
            }
            i += 1;
        }
        None
    }

    /// Total frame pages recorded in this table.
    pub fn frames_owned(&self) -> u64 {
        let mut total = 0;
        let mut i = 0;
        while i < MAX_HANDLES {
            if let Some(resource) = self.slots[i] {
                total += resource.pages();
            }
            i += 1;
        }
        total
    }

    /// True when `base` is recorded as an owned frame run.
    pub fn owns_frame(&self, base: u64) -> bool {
        let mut i = 0;
        while i < MAX_HANDLES {
            if let Some(Resource {
                kind: ResourceKind::Frame { base: b, .. },
            }) = self.slots[i]
            {
                if b == base {
                    return true;
                }
            }
            i += 1;
        }
        false
    }

    /// True when `root` is recorded as an owned page-table root.
    pub fn owns_page_table(&self, root: u64) -> bool {
        let mut i = 0;
        while i < MAX_HANDLES {
            if let Some(Resource {
                kind: ResourceKind::PageTable { root: r },
            }) = self.slots[i]
            {
                if r == root {
                    return true;
                }
            }
            i += 1;
        }
        false
    }
}

impl Default for HandleTable {
    fn default() -> Self {
        Self::new()
    }
}

/// One process record: pid, lifecycle state, owned resources.
///
/// Fields are private: construct only via [`Process::new`] (or spawn through
/// [`ProcessTable`]) so the null-pid gate cannot be bypassed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Process {
    pid: u64,
    state: ProcessState,
    handles: HandleTable,
    mailbox: Mailbox,
}

impl Process {
    /// Create a `Ready` process record. Pid 0 is refused.
    pub fn new(pid: u64) -> Result<Self, ProcessError> {
        if pid == NULL_PID {
            return Err(ProcessError::InvalidPid);
        }
        Ok(Self {
            pid,
            state: ProcessState::Ready,
            handles: HandleTable::new(),
            mailbox: Mailbox::new(),
        })
    }

    /// Process id.
    pub const fn pid(&self) -> u64 {
        self.pid
    }

    /// Current lifecycle state.
    pub const fn state(&self) -> ProcessState {
        self.state
    }

    /// `Ready` → `Running`; any other state is refused without mutation.
    pub fn start(&mut self) -> Result<(), ProcessError> {
        match self.state {
            ProcessState::Ready => {
                self.state = ProcessState::Running;
                Ok(())
            }
            _ => Err(ProcessError::IllegalTransition),
        }
    }

    /// `Ready`/`Running` → `Terminated`, releasing owned handles. Returns the
    /// number of handles released. A terminated process is terminal.
    pub fn terminate(&mut self) -> Result<u64, ProcessError> {
        match self.state {
            ProcessState::Ready | ProcessState::Running => {
                self.state = ProcessState::Terminated;
                self.mailbox = Mailbox::new();
                Ok(self.handles.clear())
            }
            ProcessState::Terminated => Err(ProcessError::IllegalTransition),
        }
    }

    /// Record an owned resource (allocator output descriptor).
    pub fn register(&mut self, resource: Resource) -> Result<HandleId, ProcessError> {
        self.handles.insert(resource)
    }

    /// Record the process address space: one allocator-owned page-table root.
    /// A second root is refused (`AddressSpaceExists`) without mutation by the
    /// shared [`HandleTable::insert`] guard, so `register` cannot bypass it and
    /// terminate cleanup can never face two candidate address spaces.
    pub fn own_address_space(&mut self, root: u64) -> Result<HandleId, ProcessError> {
        self.handles.insert(Resource::page_table(root)?)
    }

    /// The owned address-space root, if the process has one.
    pub fn address_space(&self) -> Option<u64> {
        self.handles.page_table_root()
    }

    /// `Ready`/`Running` → `Terminated`, routing every owned descriptor
    /// through `release` (the allocator-owned cleanup path). Returns the
    /// handle count whose release returned `true`; `Err(ReleaseFailed)` when
    /// any descriptor was refused. The process is terminal and its handle
    /// table empty either way, so the caller must treat that error as a
    /// failed cleanup rather than a still-live process.
    ///
    /// `ReleaseFailed` is not a silent leak only under [`HandleTable`]'s
    /// contract: a `release` callback returning `false` receives (and must
    /// retain) the refused descriptor, because this method drops its own copy
    /// when draining. The error reports that cleanup was incomplete; it does
    /// not carry the descriptors back.
    pub fn terminate_with(
        &mut self,
        release: impl FnMut(Resource) -> bool,
    ) -> Result<u64, ProcessError> {
        match self.state {
            ProcessState::Ready | ProcessState::Running => {
                self.state = ProcessState::Terminated;
                self.mailbox = Mailbox::new();
                let (released, failed) = self.handles.drain_with(release);
                if failed == 0 {
                    Ok(released)
                } else {
                    Err(ProcessError::ReleaseFailed)
                }
            }
            ProcessState::Terminated => Err(ProcessError::IllegalTransition),
        }
    }

    /// Recorded handle by id.
    pub fn handle(&self, id: HandleId) -> Option<Resource> {
        self.handles.get(id)
    }

    /// Number of recorded handles.
    pub const fn handle_count(&self) -> usize {
        self.handles.len()
    }

    /// Number of messages queued in this process's mailbox.
    pub const fn mailbox_len(&self) -> usize {
        self.mailbox.len()
    }

    /// Total frame pages recorded as owned by this process.
    pub fn frames_owned(&self) -> u64 {
        self.handles.frames_owned()
    }

    /// True when this process owns the frame run at `base`.
    pub fn owns_frame(&self, base: u64) -> bool {
        self.handles.owns_frame(base)
    }

    /// True when this process owns the page-table root at `root`.
    pub fn owns_page_table(&self, root: u64) -> bool {
        self.handles.owns_page_table(root)
    }
}

/// Fixed-capacity process table (spawn/terminate skeleton, no live dispatch).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessTable {
    slots: [Option<Process>; MAX_PROCESSES],
    current: Option<u64>,
}

impl ProcessTable {
    /// Empty process table.
    pub const fn new() -> Self {
        Self {
            slots: [None; MAX_PROCESSES],
            current: None,
        }
    }

    /// Scheduler-only context-switch hook: bind the pid the CPU is switching
    /// to. This is the single kernel-side identity source for IPC, and it is
    /// **not** part of the S11 syscall ABI. Only the scheduler calls it, on a
    /// context switch, with the pid it just dispatched. A syscall handler must
    /// never call it with a user-supplied value and then use
    /// [`Self::send_current`] / [`Self::recv_current`]: that would let a
    /// process name another pid as "current" and drain or spoof its mailbox.
    /// Crate-private so no external caller can reach the raw binding.
    // The live scheduler does not wire context switches to the process table
    // yet (S11); until it does, only the harness feature and host tests call
    // this, so a plain library build would flag it as dead code.
    #[cfg_attr(not(any(test, feature = "scheduler-harness")), allow(dead_code))]
    pub(crate) fn set_current(&mut self, pid: u64) -> Result<(), IpcError> {
        let slot = self.slot_of(pid).ok_or(IpcError::UnknownPid)?;
        let process = self.slots[slot].as_ref().ok_or(IpcError::UnknownPid)?;
        if process.state == ProcessState::Terminated {
            return Err(IpcError::SenderTerminated);
        }
        self.current = Some(pid);
        Ok(())
    }

    /// Scheduler stand-in binding for the boot-uefi guest proof only.
    ///
    /// Gated behind the `scheduler-harness` feature (enabled by the guest
    /// crate, never by a production kernel build) so the scheduler-only
    /// [`Self::set_current`] stays crate-private in the shipped kernel. This
    /// is not an ABI entry point: a syscall handler has no reason to call it.
    #[cfg(feature = "scheduler-harness")]
    pub fn bind_scheduler_current(&mut self, pid: u64) -> Result<(), IpcError> {
        self.set_current(pid)
    }

    /// Drop the current-process binding (e.g. an idle scheduler slot).
    pub fn clear_current(&mut self) {
        self.current = None;
    }

    /// Kernel-bound sender pid, if any.
    ///
    /// Advisory only: an in-place [`Process::terminate`] (via [`Self::get_mut`])
    /// cannot clear this field, so it may still name a pid whose record is
    /// terminated. Do not trust it for routing; use the fail-closed
    /// [`Self::send_current`] / [`Self::recv_current`], which re-check the
    /// record state.
    pub const fn current_pid(&self) -> Option<u64> {
        self.current
    }

    /// Create a `Ready` process. Duplicate pids and a full table are refused
    /// without touching any existing record.
    pub fn spawn(&mut self, pid: u64) -> Result<u64, ProcessError> {
        let process = Process::new(pid)?;
        let mut free = None;
        let mut i = 0;
        while i < MAX_PROCESSES {
            match self.slots[i] {
                Some(existing) if existing.pid == pid => {
                    return Err(ProcessError::DuplicatePid);
                }
                None if free.is_none() => free = Some(i),
                _ => {}
            }
            i += 1;
        }
        let slot = free.ok_or(ProcessError::TableFull)?;
        self.slots[slot] = Some(process);
        Ok(pid)
    }

    /// Terminate a process and release its handles; returns handles released.
    /// Unknown pid is refused without mutation.
    pub fn terminate(&mut self, pid: u64) -> Result<u64, ProcessError> {
        let slot = self.slot_of(pid).ok_or(ProcessError::UnknownPid)?;
        let released = match self.slots[slot].as_mut() {
            Some(process) => process.terminate()?,
            None => return Err(ProcessError::UnknownPid),
        };
        self.slots[slot] = None;
        if self.current == Some(pid) {
            self.current = None;
        }
        Ok(released)
    }

    /// Terminate a process, routing every owned descriptor through `release`
    /// (the allocator-owned cleanup path). The record is removed on both
    /// success and `ReleaseFailed`; a `ReleaseFailed` return means cleanup was
    /// incomplete and the caller must not claim a clean shutdown.
    pub fn terminate_with(
        &mut self,
        pid: u64,
        release: impl FnMut(Resource) -> bool,
    ) -> Result<u64, ProcessError> {
        let slot = self.slot_of(pid).ok_or(ProcessError::UnknownPid)?;
        let result = match self.slots[slot].as_mut() {
            Some(process) => process.terminate_with(release),
            None => return Err(ProcessError::UnknownPid),
        };
        self.slots[slot] = None;
        if self.current == Some(pid) {
            self.current = None;
        }
        result
    }

    /// Copy one bounded message from `from` into `to`'s kernel-owned mailbox.
    ///
    /// IPC semantically carries *bytes*: no [`Resource`] descriptor is moved
    /// or duplicated, so a frame base stays owned by exactly one process
    /// table. Fails closed without delivery on an unknown pid, a terminated
    /// sender or receiver, a self-send, an oversized payload, or a full
    /// receiver mailbox.
    ///
    /// `from` is a kernel-internal pid, not an ABI parameter. The S11 syscall
    /// layer must call [`Self::send_current`] (which derives the sender from
    /// the scheduler binding) and must never pass a user-supplied register as
    /// `from`, or any process could forge messages as another. Crate-private
    /// so the raw primitive is unreachable from outside the kernel.
    pub(crate) fn send(&mut self, from: u64, to: u64, payload: &[u8]) -> Result<usize, IpcError> {
        if payload.len() > MAX_MESSAGE_BYTES {
            return Err(IpcError::MessageTooLarge);
        }
        let to_slot = self.send_target(from, to)?;
        self.slots[to_slot]
            .as_mut()
            .ok_or(IpcError::UnknownPid)?
            .mailbox
            .push(Message::new(from, payload))?;
        Ok(payload.len())
    }

    /// Check the sender/destination of a send without touching a payload.
    ///
    /// Split out so the S11 syscall layer can reject an unknown/terminated
    /// sender or destination, or a full receiver mailbox, *before* it reads
    /// user memory (#58(d)): a copy that faults (or would fault under SMAP)
    /// must not happen for a message that can never be delivered. Returns the
    /// destination slot.
    fn send_target(&self, from: u64, to: u64) -> Result<usize, IpcError> {
        let from_slot = self.slot_of(from).ok_or(IpcError::UnknownPid)?;
        let to_slot = self.slot_of(to).ok_or(IpcError::UnknownPid)?;
        if from == to {
            return Err(IpcError::SelfSend);
        }
        if self.slots[from_slot]
            .as_ref()
            .ok_or(IpcError::UnknownPid)?
            .state
            == ProcessState::Terminated
        {
            return Err(IpcError::SenderTerminated);
        }
        let receiver = self.slots[to_slot].as_ref().ok_or(IpcError::UnknownPid)?;
        if receiver.state == ProcessState::Terminated {
            return Err(IpcError::ReceiverTerminated);
        }
        // #58(d): a full mailbox is also undeliverable, so refuse it before the
        // syscall layer copies the payload in. `Mailbox::push` re-checks this as
        // a backstop for callers that skip `send_target`.
        if receiver.mailbox.len() >= MAX_MESSAGES {
            return Err(IpcError::MailboxFull);
        }
        Ok(to_slot)
    }

    /// Validate a [`Self::send_current`] destination without delivering or
    /// reading any payload. Lets the syscall layer fail closed on identity and
    /// mailbox capacity before it copies from user memory.
    pub fn validate_send_current(&self, to: u64) -> Result<(), IpcError> {
        let from = self.current.ok_or(IpcError::NoCurrentProcess)?;
        self.send_target(from, to).map(|_| ())
    }

    /// ABI-facing send. Takes no sender argument at all: the sender pid is
    /// the kernel-bound current process, so CPL3 cannot name another process
    /// as the origin. Fails closed with [`IpcError::NoCurrentProcess`] when no
    /// process is bound.
    pub fn send_current(&mut self, to: u64, payload: &[u8]) -> Result<usize, IpcError> {
        let from = self.current.ok_or(IpcError::NoCurrentProcess)?;
        self.send(from, to, payload)
    }

    /// Pop the oldest message from `pid`'s mailbox. Fails closed on an
    /// unknown/terminated receiver or an empty mailbox (no mutation).
    ///
    /// `pid` is a kernel-internal receiver identity, not an ABI parameter.
    /// The S11 syscall layer must call [`Self::recv_current`] and nothing
    /// else; it must never pass a user-supplied register as `pid` or bind a
    /// user value with [`Self::set_current`], or any process could drain or
    /// steal another process's mailbox. Crate-private so the raw primitive is
    /// unreachable from outside the kernel.
    pub(crate) fn recv(&mut self, pid: u64) -> Result<Message, IpcError> {
        let slot = self.slot_of(pid).ok_or(IpcError::UnknownPid)?;
        let process = self.slots[slot].as_mut().ok_or(IpcError::UnknownPid)?;
        if process.state == ProcessState::Terminated {
            return Err(IpcError::ReceiverTerminated);
        }
        process.mailbox.pop().ok_or(IpcError::MailboxEmpty)
    }

    /// ABI-facing receive. Takes no receiver argument at all: the mailbox
    /// owner is the kernel-bound current process, so CPL3 cannot name another
    /// process and drain its inbox. Fails closed with
    /// [`IpcError::NoCurrentProcess`] when no process is bound.
    pub fn recv_current(&mut self) -> Result<Message, IpcError> {
        let pid = self.current.ok_or(IpcError::NoCurrentProcess)?;
        self.recv(pid)
    }

    /// ABI-facing fail-closed receive with copy-out.
    ///
    /// Peeks the head of the kernel-bound current process's mailbox, hands it
    /// to `copy_out`, and pops it **only** when `copy_out` returns `Ok(())`.
    /// A `CopyOut` refusal (destination too small or faulting) leaves the
    /// message queued, so a caller can retry with a larger buffer instead of
    /// losing the message. Like [`Self::recv_current`], the receiver identity
    /// is the kernel binding, never a user-supplied pid.
    pub fn recv_current_with<E>(
        &mut self,
        copy_out: impl FnOnce(&Message) -> Result<(), E>,
    ) -> Result<Message, RecvError<E>> {
        let pid = self
            .current
            .ok_or(RecvError::Ipc(IpcError::NoCurrentProcess))?;
        let slot = self
            .slot_of(pid)
            .ok_or(RecvError::Ipc(IpcError::UnknownPid))?;
        let process = self
            .slots
            .get_mut(slot)
            .and_then(Option::as_mut)
            .ok_or(RecvError::Ipc(IpcError::UnknownPid))?;
        if process.state == ProcessState::Terminated {
            return Err(RecvError::Ipc(IpcError::ReceiverTerminated));
        }
        let message = process
            .mailbox
            .peek()
            .ok_or(RecvError::Ipc(IpcError::MailboxEmpty))?;
        copy_out(&message).map_err(RecvError::CopyOut)?;
        process
            .mailbox
            .pop()
            .ok_or(RecvError::Ipc(IpcError::MailboxEmpty))?;
        Ok(message)
    }

    /// Shared process record by pid.
    pub fn get(&self, pid: u64) -> Option<&Process> {
        self.slot_of(pid).and_then(|slot| self.slots[slot].as_ref())
    }

    /// Mutable process record by pid.
    pub fn get_mut(&mut self, pid: u64) -> Option<&mut Process> {
        self.slot_of(pid).and_then(|slot| self.slots[slot].as_mut())
    }

    /// Number of live process records.
    pub fn len(&self) -> usize {
        let mut count = 0;
        let mut i = 0;
        while i < MAX_PROCESSES {
            if self.slots[i].is_some() {
                count += 1;
            }
            i += 1;
        }
        count
    }

    /// True when no process is live.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn slot_of(&self, pid: u64) -> Option<usize> {
        let mut i = 0;
        while i < MAX_PROCESSES {
            if let Some(process) = self.slots[i] {
                if process.pid == pid {
                    return Some(i);
                }
            }
            i += 1;
        }
        None
    }
}

impl Default for ProcessTable {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_pid_is_refused() {
        assert_eq!(Process::new(NULL_PID), Err(ProcessError::InvalidPid));
        assert_eq!(
            ProcessTable::new().spawn(NULL_PID),
            Err(ProcessError::InvalidPid)
        );
    }

    #[test]
    fn lifecycle_ready_running_terminated_is_monotonic() {
        let mut p = Process::new(1).unwrap();
        assert_eq!(p.state(), ProcessState::Ready);
        assert_eq!(p.terminate(), Ok(0));
        assert_eq!(p.state(), ProcessState::Terminated);
        assert_eq!(p.start(), Err(ProcessError::IllegalTransition));
        assert_eq!(p.terminate(), Err(ProcessError::IllegalTransition));
        assert_eq!(p.state(), ProcessState::Terminated);

        let mut r = Process::new(2).unwrap();
        assert_eq!(r.start(), Ok(()));
        assert_eq!(r.state(), ProcessState::Running);
        assert_eq!(r.start(), Err(ProcessError::IllegalTransition));
        assert_eq!(r.terminate(), Ok(0));
    }

    #[test]
    fn terminate_releases_only_own_handles() {
        let mut p = Process::new(1).unwrap();
        p.register(Resource::frame(0x1000, 2).unwrap()).unwrap();
        p.register(Resource::page_table(0x9000).unwrap()).unwrap();
        assert_eq!(p.handle_count(), 2);
        assert_eq!(p.frames_owned(), 2);
        assert!(p.owns_frame(0x1000));
        assert!(p.owns_page_table(0x9000));
        assert_eq!(p.terminate(), Ok(2));
        assert_eq!(p.handle_count(), 0);
        assert_eq!(p.frames_owned(), 0);
        assert!(!p.owns_frame(0x1000));
        assert!(!p.owns_page_table(0x9000));
    }

    #[test]
    fn two_processes_are_isolated_across_spawn_and_terminate() {
        // Cheapest disconfirm agreed on REVIEW #896: spawn two records,
        // terminate one, and assert the survivor's handle table and frames
        // are untouched.
        let mut table = ProcessTable::new();
        assert_eq!(table.spawn(1), Ok(1));
        assert_eq!(table.spawn(2), Ok(2));

        table
            .get_mut(1)
            .unwrap()
            .register(Resource::frame(0x1000, 1).unwrap())
            .unwrap();
        table
            .get_mut(1)
            .unwrap()
            .register(Resource::page_table(0x3000).unwrap())
            .unwrap();
        table
            .get_mut(2)
            .unwrap()
            .register(Resource::frame(0x2000, 2).unwrap())
            .unwrap();

        assert_eq!(table.get(1).unwrap().frames_owned(), 1);
        assert_eq!(table.get(2).unwrap().frames_owned(), 2);

        assert_eq!(table.terminate(1), Ok(2));
        assert!(table.get(1).is_none());
        assert_eq!(table.len(), 1);

        let survivor = table.get(2).unwrap();
        assert_eq!(survivor.state(), ProcessState::Ready);
        assert_eq!(survivor.handle_count(), 1);
        assert_eq!(survivor.frames_owned(), 2);
        assert!(survivor.owns_frame(0x2000));
        assert!(!survivor.owns_frame(0x1000));
        assert!(!survivor.owns_page_table(0x3000));
    }

    #[test]
    fn duplicate_spawn_refused_without_mutation() {
        let mut table = ProcessTable::new();
        table.spawn(7).unwrap();
        table
            .get_mut(7)
            .unwrap()
            .register(Resource::frame(0x4000, 1).unwrap())
            .unwrap();
        assert_eq!(table.spawn(7), Err(ProcessError::DuplicatePid));
        assert_eq!(table.len(), 1);
        assert_eq!(table.get(7).unwrap().handle_count(), 1);
    }

    #[test]
    fn terminate_unknown_pid_is_refused_without_mutation() {
        let mut table = ProcessTable::new();
        table.spawn(1).unwrap();
        assert_eq!(table.terminate(2), Err(ProcessError::UnknownPid));
        assert_eq!(table.len(), 1);
        assert_eq!(table.get(1).unwrap().state(), ProcessState::Ready);
    }

    #[test]
    fn table_capacity_is_bounded_and_fails_closed() {
        let mut table = ProcessTable::new();
        let mut pid = 1;
        while pid <= MAX_PROCESSES as u64 {
            assert_eq!(table.spawn(pid), Ok(pid));
            pid += 1;
        }
        assert_eq!(table.len(), MAX_PROCESSES);
        assert_eq!(table.spawn(pid), Err(ProcessError::TableFull));
        assert_eq!(table.len(), MAX_PROCESSES);
    }

    #[test]
    fn handle_capacity_is_bounded_and_fails_closed() {
        let mut p = Process::new(1).unwrap();
        let mut base = 0x1000;
        let mut n = 0;
        while n < MAX_HANDLES {
            p.register(Resource::frame(base, 1).unwrap()).unwrap();
            base += PAGE_SIZE;
            n += 1;
        }
        assert_eq!(p.handle_count(), MAX_HANDLES);
        assert_eq!(
            p.register(Resource::frame(base, 1).unwrap()),
            Err(ProcessError::HandleTableFull)
        );
        assert_eq!(p.handle_count(), MAX_HANDLES);
        assert!(!p.owns_frame(base));
    }

    #[test]
    fn resource_descriptors_validate_allocator_output_shape() {
        // Null, zero-length, unaligned, and overflowing descriptors must not
        // be recorded (S09 #42 allocator-owned discipline: record what the
        // allocator actually handed out, never a degenerate handle).
        assert_eq!(Resource::frame(0, 1), Err(ProcessError::InvalidResource));
        assert_eq!(
            Resource::frame(0x1000, 0),
            Err(ProcessError::InvalidResource)
        );
        assert_eq!(
            Resource::frame(0x1001, 1),
            Err(ProcessError::InvalidResource)
        );
        assert_eq!(
            Resource::frame(PAGE_SIZE, u64::MAX),
            Err(ProcessError::InvalidResource)
        );
        assert_eq!(Resource::page_table(0), Err(ProcessError::InvalidResource));
        assert_eq!(
            Resource::page_table(0x1001),
            Err(ProcessError::InvalidResource)
        );

        let frame = Resource::frame(0x1000, 3).unwrap();
        assert_eq!(
            frame.kind(),
            ResourceKind::Frame {
                base: 0x1000,
                pages: 3
            }
        );
        assert_eq!(frame.pages(), 3);
        let root = Resource::page_table(0x9000).unwrap();
        assert_eq!(root.kind(), ResourceKind::PageTable { root: 0x9000 });
        assert_eq!(root.pages(), 0);
    }

    #[test]
    fn handles_are_reused_after_clear_and_unique_before() {
        let mut t = HandleTable::new();
        let a = t.insert(Resource::frame(0x1000, 1).unwrap()).unwrap();
        let b = t.insert(Resource::frame(0x2000, 1).unwrap()).unwrap();
        assert_ne!(a, b);
        assert_eq!(t.get(a), Some(Resource::frame(0x1000, 1).unwrap()));
        assert_eq!(t.get(b), Some(Resource::frame(0x2000, 1).unwrap()));
        assert_eq!(t.clear(), 2);
        assert!(t.is_empty());
        assert_eq!(t.get(a), None);
        let c = t.insert(Resource::frame(0x3000, 1).unwrap()).unwrap();
        assert_eq!(c, a);
        assert_eq!(t.len(), 1);
    }

    #[test]
    fn address_space_is_single_and_validated() {
        let mut p = Process::new(1).unwrap();
        assert_eq!(p.address_space(), None);
        // Degenerate roots are refused and leave the process rootless.
        assert_eq!(p.own_address_space(0), Err(ProcessError::InvalidResource));
        assert_eq!(
            p.own_address_space(0x1001),
            Err(ProcessError::InvalidResource)
        );
        assert_eq!(p.address_space(), None);

        p.own_address_space(0x9000).unwrap();
        assert_eq!(p.address_space(), Some(0x9000));
        // A second address space is refused without touching the first.
        assert_eq!(
            p.own_address_space(0xA000),
            Err(ProcessError::AddressSpaceExists)
        );
        assert_eq!(p.address_space(), Some(0x9000));
        assert_eq!(p.handle_count(), 1);
        assert!(p.owns_page_table(0x9000));
        assert!(!p.owns_page_table(0xA000));
    }

    #[test]
    fn register_cannot_bypass_single_root_invariant() {
        // REVIEW #905 finding 1: `register` used to accept a second page-table
        // root, so `address_space()` could report one root while another
        // existed and terminate had two candidates. The guard lives in
        // HandleTable::insert now, so both entry points refuse without
        // mutation (no leaked handle slot, first root intact).
        let mut p = Process::new(1).unwrap();
        p.own_address_space(0x9000).unwrap();
        assert_eq!(
            p.register(Resource::page_table(0xA000).unwrap()),
            Err(ProcessError::AddressSpaceExists)
        );
        assert_eq!(p.address_space(), Some(0x9000));
        assert_eq!(p.handle_count(), 1);
        assert!(p.owns_page_table(0x9000));
        assert!(!p.owns_page_table(0xA000));

        // Reverse order (register first) takes the same guard.
        let mut q = Process::new(2).unwrap();
        q.register(Resource::page_table(0xB000).unwrap()).unwrap();
        assert_eq!(
            q.own_address_space(0xC000),
            Err(ProcessError::AddressSpaceExists)
        );
        assert_eq!(
            q.register(Resource::page_table(0xC000).unwrap()),
            Err(ProcessError::AddressSpaceExists)
        );
        assert_eq!(q.address_space(), Some(0xB000));
        assert_eq!(q.handle_count(), 1);
    }

    #[test]
    fn refused_release_still_hands_descriptor_to_caller() {
        // REVIEW #905 finding 2 contract: on `false` the callback owns the
        // descriptor and can retain it for recovery; nothing is dropped by the
        // table. (A releaser that drops on false still leaks — documented.)
        let mut p = Process::new(1).unwrap();
        p.own_address_space(0x9000).unwrap();
        p.register(Resource::frame(0x1000, 1).unwrap()).unwrap();
        let mut retained: [Option<Resource>; 2] = [None; 2];
        let mut retained_len = 0usize;
        let mut calls = 0usize;
        assert_eq!(
            p.terminate_with(|resource| {
                calls += 1;
                if calls == 1 {
                    retained[retained_len] = Some(resource);
                    retained_len += 1;
                    false
                } else {
                    true
                }
            }),
            Err(ProcessError::ReleaseFailed)
        );
        assert_eq!(retained_len, 1);
        assert_eq!(retained[0], Some(Resource::page_table(0x9000).unwrap()));
        assert_eq!(p.handle_count(), 0);
    }

    #[test]
    fn terminate_with_routes_only_own_resources_and_clears() {
        let mut table = ProcessTable::new();
        table.spawn(1).unwrap();
        table.spawn(2).unwrap();
        table.get_mut(1).unwrap().own_address_space(0x9000).unwrap();
        table
            .get_mut(1)
            .unwrap()
            .register(Resource::frame(0x1000, 2).unwrap())
            .unwrap();
        table.get_mut(2).unwrap().own_address_space(0xB000).unwrap();
        table
            .get_mut(2)
            .unwrap()
            .register(Resource::frame(0x2000, 1).unwrap())
            .unwrap();

        let mut seen: [Option<Resource>; 4] = [None; 4];
        let mut seen_len = 0usize;
        let released = table
            .terminate_with(1, |resource| {
                seen[seen_len] = Some(resource);
                seen_len += 1;
                true
            })
            .unwrap();
        assert_eq!(released, 2);
        assert_eq!(seen_len, 2);
        assert_eq!(seen[0], Some(Resource::page_table(0x9000).unwrap()));
        assert_eq!(seen[1], Some(Resource::frame(0x1000, 2).unwrap()));
        assert!(table.get(1).is_none());

        let survivor = table.get(2).unwrap();
        assert_eq!(survivor.state(), ProcessState::Ready);
        assert_eq!(survivor.address_space(), Some(0xB000));
        assert_eq!(survivor.frames_owned(), 1);
        assert!(survivor.owns_frame(0x2000));
        assert!(!survivor.owns_page_table(0x9000));
        assert!(!survivor.owns_frame(0x1000));
    }

    #[test]
    fn terminate_with_reports_release_failure_and_is_terminal() {
        let mut p = Process::new(1).unwrap();
        p.own_address_space(0x9000).unwrap();
        p.register(Resource::frame(0x1000, 1).unwrap()).unwrap();
        // Every release refused: the process is still terminated, but the
        // caller sees the failed cleanup, never a silent drop.
        assert_eq!(
            p.terminate_with(|_| false),
            Err(ProcessError::ReleaseFailed)
        );
        assert_eq!(p.state(), ProcessState::Terminated);
        assert_eq!(p.handle_count(), 0);
        assert_eq!(p.address_space(), None);
        assert_eq!(
            p.terminate_with(|_| true),
            Err(ProcessError::IllegalTransition)
        );
    }

    #[test]
    fn terminate_with_partial_failure_reports_failure_after_draining() {
        let mut p = Process::new(1).unwrap();
        p.own_address_space(0x9000).unwrap();
        p.register(Resource::frame(0x1000, 1).unwrap()).unwrap();
        let mut calls = 0usize;
        // Refuse only the second descriptor; everything is still drained.
        assert_eq!(
            p.terminate_with(|_| {
                calls += 1;
                calls == 1
            }),
            Err(ProcessError::ReleaseFailed)
        );
        assert_eq!(calls, 2);
        assert_eq!(p.handle_count(), 0);
    }

    #[test]
    fn ipc_delivers_between_live_processes_without_sharing_frames() {
        let mut table = ProcessTable::new();
        table.spawn(1).unwrap();
        table.spawn(2).unwrap();
        table.get_mut(1).unwrap().start().unwrap();
        table.get_mut(2).unwrap().start().unwrap();
        table
            .get_mut(1)
            .unwrap()
            .register(Resource::frame(0x1000, 1).unwrap())
            .unwrap();
        table
            .get_mut(2)
            .unwrap()
            .register(Resource::frame(0x2000, 2).unwrap())
            .unwrap();

        // Each frame base starts in exactly one process table.
        assert!(table.get(1).unwrap().owns_frame(0x1000));
        assert!(!table.get(1).unwrap().owns_frame(0x2000));
        assert!(table.get(2).unwrap().owns_frame(0x2000));
        assert!(!table.get(2).unwrap().owns_frame(0x1000));

        assert_eq!(table.send(1, 2, b"hello"), Ok(5));
        assert_eq!(table.get(2).unwrap().mailbox_len(), 1);
        assert_eq!(table.get(1).unwrap().mailbox_len(), 0);

        // Delivery copies bytes only: no descriptor moved or duplicated.
        assert!(table.get(1).unwrap().owns_frame(0x1000));
        assert!(table.get(2).unwrap().owns_frame(0x2000));
        assert!(!table.get(1).unwrap().owns_frame(0x2000));
        assert!(!table.get(2).unwrap().owns_frame(0x1000));
        assert_eq!(table.get(1).unwrap().handle_count(), 1);
        assert_eq!(table.get(2).unwrap().handle_count(), 1);

        let message = table.recv(2).unwrap();
        assert_eq!(message.from(), 1);
        assert_eq!(message.len(), 5);
        assert_eq!(message.bytes(), b"hello");
        assert_eq!(table.recv(2), Err(IpcError::MailboxEmpty));
    }

    #[test]
    fn ipc_fails_closed_on_bad_targets_and_full_mailbox() {
        let mut table = ProcessTable::new();
        table.spawn(1).unwrap();
        table.spawn(2).unwrap();
        table.get_mut(1).unwrap().start().unwrap();
        table.get_mut(2).unwrap().start().unwrap();

        assert_eq!(table.send(1, 1, b"x"), Err(IpcError::SelfSend));
        assert_eq!(table.send(9, 2, b"x"), Err(IpcError::UnknownPid));
        assert_eq!(table.send(1, 9, b"x"), Err(IpcError::UnknownPid));
        assert_eq!(table.recv(9), Err(IpcError::UnknownPid));
        assert_eq!(
            table.send(1, 2, &[0u8; MAX_MESSAGE_BYTES + 1]),
            Err(IpcError::MessageTooLarge)
        );
        assert_eq!(table.get(2).unwrap().mailbox_len(), 0);

        let mut n = 0;
        while n < MAX_MESSAGES {
            assert_eq!(table.send(1, 2, b"x"), Ok(1));
            n += 1;
        }
        assert_eq!(table.get(2).unwrap().mailbox_len(), MAX_MESSAGES);
        assert_eq!(table.send(1, 2, b"x"), Err(IpcError::MailboxFull));
        assert_eq!(table.get(2).unwrap().mailbox_len(), MAX_MESSAGES);
    }

    #[test]
    fn ipc_refuses_terminated_sender_and_receiver() {
        let mut table = ProcessTable::new();
        table.spawn(1).unwrap();
        table.spawn(2).unwrap();
        table.get_mut(1).unwrap().start().unwrap();
        table.get_mut(2).unwrap().start().unwrap();
        assert_eq!(table.get_mut(2).unwrap().terminate(), Ok(0));

        assert_eq!(table.send(1, 2, b"x"), Err(IpcError::ReceiverTerminated));
        assert_eq!(table.send(2, 1, b"x"), Err(IpcError::SenderTerminated));
        assert_eq!(table.recv(2), Err(IpcError::ReceiverTerminated));
        assert_eq!(table.get(2).unwrap().mailbox_len(), 0);
    }

    #[test]
    fn ipc_sender_identity_is_kernel_current_not_call_supplied() {
        let mut table = ProcessTable::new();
        table.spawn(1).unwrap();
        table.spawn(2).unwrap();
        table.get_mut(1).unwrap().start().unwrap();
        table.get_mut(2).unwrap().start().unwrap();

        // ABI-facing send has no sender argument: unbound current fails closed.
        assert_eq!(table.send_current(2, b"x"), Err(IpcError::NoCurrentProcess));
        assert_eq!(table.get(2).unwrap().mailbox_len(), 0);

        table.set_current(1).unwrap();
        assert_eq!(table.current_pid(), Some(1));
        assert_eq!(table.send_current(2, b"hello"), Ok(5));
        assert_eq!(table.recv(2).unwrap().from(), 1);

        // Switching the kernel's current process changes the derived sender;
        // there is no `from` argument an ABI layer could spoof.
        table.set_current(2).unwrap();
        assert_eq!(table.send_current(1, b"y"), Ok(1));
        assert_eq!(table.recv(1).unwrap().from(), 2);

        // Current must be a live table pid.
        assert_eq!(table.set_current(9), Err(IpcError::UnknownPid));
        table.get_mut(1).unwrap().terminate().unwrap();
        assert_eq!(table.set_current(1), Err(IpcError::SenderTerminated));

        // Terminating and removing the current process drops the binding.
        table.set_current(2).unwrap();
        table.terminate(2).unwrap();
        assert_eq!(table.current_pid(), None);
        assert_eq!(table.send_current(1, b"z"), Err(IpcError::NoCurrentProcess));
    }

    #[test]
    fn ipc_recv_identity_is_kernel_current_not_call_supplied() {
        let mut table = ProcessTable::new();
        table.spawn(1).unwrap();
        table.spawn(2).unwrap();
        table.get_mut(1).unwrap().start().unwrap();
        table.get_mut(2).unwrap().start().unwrap();
        assert_eq!(table.send(1, 2, b"for-2"), Ok(5));

        // ABI-facing receive has no receiver argument: unbound current fails
        // closed without touching 2's queued message.
        assert_eq!(table.recv_current(), Err(IpcError::NoCurrentProcess));
        assert_eq!(table.get(2).unwrap().mailbox_len(), 1);

        // current=1 cannot drain 2's mailbox: recv_current only ever looks at
        // the kernel-bound current process.
        table.set_current(1).unwrap();
        assert_eq!(table.recv_current(), Err(IpcError::MailboxEmpty));
        assert_eq!(table.get(2).unwrap().mailbox_len(), 1);

        // current=1 receives its own message.
        assert_eq!(table.send(2, 1, b"for-1"), Ok(5));
        let own = table.recv_current().unwrap();
        assert_eq!(own.from(), 2);
        assert_eq!(own.bytes(), b"for-1");
        assert_eq!(table.recv_current(), Err(IpcError::MailboxEmpty));

        // Switching the current process lets 2 drain its own inbox; there is
        // no `pid` argument an ABI layer could point at another process.
        table.set_current(2).unwrap();
        let delivered = table.recv_current().unwrap();
        assert_eq!(delivered.from(), 1);
        assert_eq!(delivered.bytes(), b"for-2");
        assert_eq!(table.recv_current(), Err(IpcError::MailboxEmpty));
    }

    #[test]
    fn terminate_clears_queued_mailbox() {
        let mut table = ProcessTable::new();
        table.spawn(1).unwrap();
        table.spawn(2).unwrap();
        table.get_mut(1).unwrap().start().unwrap();
        table.get_mut(2).unwrap().start().unwrap();
        assert_eq!(table.send(1, 2, b"queued"), Ok(6));
        assert_eq!(table.get(2).unwrap().mailbox_len(), 1);

        table.get_mut(2).unwrap().terminate().unwrap();
        assert_eq!(table.get(2).unwrap().mailbox_len(), 0);
    }

    #[test]
    fn ipc_mailbox_preserves_fifo_order() {
        let mut table = ProcessTable::new();
        table.spawn(1).unwrap();
        table.spawn(2).unwrap();
        table.get_mut(1).unwrap().start().unwrap();
        table.get_mut(2).unwrap().start().unwrap();

        assert_eq!(table.send(1, 2, b"a"), Ok(1));
        assert_eq!(table.send(1, 2, b"bb"), Ok(2));
        assert_eq!(table.send(1, 2, b"ccc"), Ok(3));

        assert_eq!(table.recv(2).unwrap().bytes(), b"a");
        assert_eq!(table.recv(2).unwrap().len(), 2);
        assert_eq!(table.recv(2).unwrap().bytes(), b"ccc");
        assert_eq!(table.recv(2), Err(IpcError::MailboxEmpty));
    }
}
