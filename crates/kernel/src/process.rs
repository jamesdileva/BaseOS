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
//! page tables. Termination clears only that process's handle table — the
//! cheap disconfirm is a two-process test asserting the survivor's handles
//! and frames are untouched.

/// Reserved null-process sentinel: pid 0 can never name a live process.
pub const NULL_PID: u64 = 0;

/// Page size used by resource validation (matches the kernel 4 KiB frames).
pub const PAGE_SIZE: u64 = 4096;

/// Maximum process records in a [`ProcessTable`].
pub const MAX_PROCESSES: usize = 16;

/// Maximum owned handles per process.
pub const MAX_HANDLES: usize = 16;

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

    /// Record a resource. Fails closed when the table is full.
    pub fn insert(&mut self, resource: Resource) -> Result<HandleId, ProcessError> {
        if self.len >= MAX_HANDLES {
            return Err(ProcessError::HandleTableFull);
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
                Ok(self.handles.clear())
            }
            ProcessState::Terminated => Err(ProcessError::IllegalTransition),
        }
    }

    /// Record an owned resource (allocator output descriptor).
    pub fn register(&mut self, resource: Resource) -> Result<HandleId, ProcessError> {
        self.handles.insert(resource)
    }

    /// Recorded handle by id.
    pub fn handle(&self, id: HandleId) -> Option<Resource> {
        self.handles.get(id)
    }

    /// Number of recorded handles.
    pub const fn handle_count(&self) -> usize {
        self.handles.len()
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
}

impl ProcessTable {
    /// Empty process table.
    pub const fn new() -> Self {
        Self {
            slots: [None; MAX_PROCESSES],
        }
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
        Ok(released)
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
}
