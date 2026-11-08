#[cfg(windows)]
pub mod job {
    use std::os::windows::io::RawHandle;
    use std::ptr;
    use tracing::{debug, error};
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, SetInformationJobObject,
        JobObjectExtendedLimitInformation, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_JOB_MEMORY,
    };

    pub struct JobObject {
        handle: HANDLE,
    }

    unsafe impl Send for JobObject {}
    unsafe impl Sync for JobObject {}

    impl JobObject {
        pub fn new(max_memory_bytes: Option<usize>) -> Option<Self> {
            unsafe {
                let handle = CreateJobObjectW(ptr::null(), ptr::null());
                if handle == 0 || handle == INVALID_HANDLE_VALUE {
                    error!("Failed to create Windows Job Object");
                    return None;
                }

                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

                if let Some(mem_limit) = max_memory_bytes {
                    if mem_limit > 0 {
                        info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_JOB_MEMORY;
                        info.JobMemoryLimit = mem_limit;
                    }
                }

                let success = SetInformationJobObject(
                    handle,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const _,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );

                if success == 0 {
                    error!("Failed to set limits on Windows Job Object");
                    CloseHandle(handle);
                    return None;
                }

                debug!("Initialized Windows Job Object with KILL_ON_JOB_CLOSE (Memory Limit: {:?} bytes)", max_memory_bytes);
                Some(Self { handle })
            }
        }

        pub fn assign_process(&self, process_handle: RawHandle) -> bool {
            unsafe {
                let success = AssignProcessToJobObject(self.handle, process_handle as HANDLE);
                if success == 0 {
                    error!("Failed to assign process to Job Object");
                    false
                } else {
                    debug!("Successfully assigned process to Job Object");
                    true
                }
            }
        }
    }

    impl Drop for JobObject {
        fn drop(&mut self) {
            unsafe {
                if self.handle != 0 && self.handle != INVALID_HANDLE_VALUE {
                    CloseHandle(self.handle);
                }
            }
        }
    }
}
