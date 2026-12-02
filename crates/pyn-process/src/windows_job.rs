//! Win32 Job Objects: every app instance lives in its own job, so the whole process tree can be
//! killed at once (`terminate`, or automatically when the handle closes) and optionally capped in memory.

#[cfg(windows)]
pub mod job {
    use std::io;
    use std::os::windows::io::RawHandle;
    use std::sync::OnceLock;
    use tracing::{debug, warn};
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_MORE_DATA, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation,
        QueryInformationJobObject, SetInformationJobObject, TerminateJobObject, JOBOBJECT_BASIC_PROCESS_ID_LIST,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, OpenThread, ResumeThread, PROCESS_QUERY_LIMITED_INFORMATION, THREAD_SUSPEND_RESUME,
    };

    pub struct JobObject {
        handle: HANDLE,
    }

    // The handle is only used through thread-safe Win32 calls.
    unsafe impl Send for JobObject {}
    unsafe impl Sync for JobObject {}

    impl JobObject {
        /// Job with KILL_ON_JOB_CLOSE; with `max_memory_bytes`, a commit limit for the whole tree.
        pub fn new(max_memory_bytes: Option<usize>) -> io::Result<Self> {
            unsafe {
                let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if handle == 0 || handle == INVALID_HANDLE_VALUE {
                    return Err(io::Error::last_os_error());
                }
                let job = Self { handle };

                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                if let Some(limit) = max_memory_bytes.filter(|&l| l > 0) {
                    info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_JOB_MEMORY;
                    info.JobMemoryLimit = limit;
                }
                let ok = SetInformationJobObject(
                    job.handle,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const _,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                if ok == 0 {
                    return Err(io::Error::last_os_error());
                }
                debug!("Created Job Object (memory limit: {:?} bytes)", max_memory_bytes);
                Ok(job)
            }
        }

        pub fn assign(&self, process: RawHandle) -> io::Result<()> {
            if unsafe { AssignProcessToJobObject(self.handle, process as HANDLE) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        /// Kills every process in the job (the whole tree of the instance).
        pub fn terminate(&self) {
            if unsafe { TerminateJobObject(self.handle, 1) } == 0 {
                // Callers then wait for the exit; without this the only trace is a later "still running".
                warn!("TerminateJobObject failed: {}", io::Error::last_os_error());
            }
        }

        /// PIDs of every live process in the job: exactly the instance's tree, from the kernel,
        /// without scanning the system process list (and immune to parent-PID reuse).
        pub fn process_ids(&self) -> io::Result<Vec<u32>> {
            let mut capacity = 64usize;
            loop {
                // The header (two u32) fits in two usize words on any target; PID slots follow.
                let header_words = 2;
                let mut buffer = vec![0usize; header_words + capacity];
                let byte_len = std::mem::size_of_val(buffer.as_slice()) as u32;
                let ok = unsafe {
                    QueryInformationJobObject(
                        self.handle,
                        JobObjectBasicProcessIdList,
                        buffer.as_mut_ptr() as *mut _,
                        byte_len,
                        std::ptr::null_mut(),
                    )
                };
                // Everything is read through raw pointers derived from the whole buffer: the PID array
                // runs past the struct's declared one-element `ProcessIdList`, which a reference to the
                // struct would not cover.
                let header = buffer.as_ptr() as *const JOBOBJECT_BASIC_PROCESS_ID_LIST;
                let assigned = unsafe { std::ptr::addr_of!((*header).NumberOfAssignedProcesses).read() } as usize;
                if ok == 0 {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error() == Some(ERROR_MORE_DATA as i32) && assigned > capacity {
                        capacity = assigned + 16;
                        continue;
                    }
                    return Err(err);
                }
                let listed = unsafe { std::ptr::addr_of!((*header).NumberOfProcessIdsInList).read() } as usize;
                if assigned > listed {
                    capacity = assigned + 16;
                    continue; // processes were added while we asked
                }
                let offset = std::mem::offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList);
                let first = unsafe { buffer.as_ptr().cast::<u8>().add(offset) }.cast::<usize>();
                // The kernel never reports more PIDs than the buffer holds.
                let listed = listed.min(capacity);
                let ids = unsafe { std::slice::from_raw_parts(first, listed) };
                return Ok(ids.iter().map(|&pid| pid as u32).collect());
            }
        }

        /// Sum of the working sets of every process in the job (same measure as Task Manager's
        /// "Memory" column). Processes that exit while we measure are skipped.
        pub fn working_set_bytes(&self) -> io::Result<u64> {
            Ok(self.process_ids()?.into_iter().filter_map(process_working_set).sum())
        }
    }

    fn process_working_set(pid: u32) -> Option<u64> {
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle == 0 {
                return None;
            }
            let mut counters: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
            counters.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
            let ok = K32GetProcessMemoryInfo(handle, &mut counters, counters.cb);
            CloseHandle(handle);
            (ok != 0).then_some(counters.WorkingSetSize as u64)
        }
    }

    impl Drop for JobObject {
        fn drop(&mut self) {
            // KILL_ON_JOB_CLOSE: closing the last handle kills anything still in the job.
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }

    type NtResumeProcessFn = unsafe extern "system" fn(HANDLE) -> i32;

    /// `ntdll!NtResumeProcess`, looked up once. It is undocumented but has been stable since Windows XP;
    /// when it is missing, `resume_process` falls back to the documented (slower) thread walk.
    fn nt_resume_process() -> Option<NtResumeProcessFn> {
        static FUNCTION: OnceLock<Option<NtResumeProcessFn>> = OnceLock::new();
        *FUNCTION.get_or_init(|| unsafe {
            let ntdll: Vec<u16> = "ntdll.dll\0".encode_utf16().collect();
            let module = GetModuleHandleW(ntdll.as_ptr());
            if module == 0 {
                return None;
            }
            let address = GetProcAddress(module, c"NtResumeProcess".as_ptr().cast())?;
            Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, NtResumeProcessFn>(address))
        })
    }

    /// Resumes a process created with CREATE_SUSPENDED. Spawning suspended and assigning to the job
    /// *before* resuming means no child can start outside the job.
    ///
    /// One kernel call through `NtResumeProcess` on the process handle; otherwise a walk over the
    /// system thread list (a snapshot of every thread on the machine) to resume the main thread.
    pub fn resume_process(process: RawHandle, pid: u32) -> io::Result<()> {
        if let Some(resume) = nt_resume_process() {
            // NTSTATUS: negative values are errors.
            if unsafe { resume(process as HANDLE) } >= 0 {
                return Ok(());
            }
            debug!("NtResumeProcess failed for {}; falling back to the thread walk", pid);
        }
        resume_threads(pid)
    }

    fn resume_threads(pid: u32) -> io::Result<()> {
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snapshot == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            let mut entry: THREADENTRY32 = std::mem::zeroed();
            entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
            let mut resumed = 0;
            let mut more = Thread32First(snapshot, &mut entry) != 0;
            while more {
                if entry.th32OwnerProcessID == pid {
                    let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                    if thread != 0 {
                        if ResumeThread(thread) != u32::MAX {
                            resumed += 1;
                        }
                        CloseHandle(thread);
                    }
                }
                more = Thread32Next(snapshot, &mut entry) != 0;
            }
            CloseHandle(snapshot);
            if resumed == 0 {
                return Err(io::Error::other(format!("could not resume any thread of process {}", pid)));
            }
            Ok(())
        }
    }
}
