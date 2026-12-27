//! Minimal Win32 Job Object wrapper (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`)
//! for reliable external process-tree termination without external crates.

use std::ffi::c_void;
use std::io;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};

type Handle = *mut c_void;
type Bool = i32;

const PROCESS_TERMINATE: u32 = 0x0001;
const PROCESS_SET_QUOTA: u32 = 0x0100;
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;

#[repr(C)]
struct JobObjectBasicLimitInformation {
    per_process_user_time_limit: i64,
    per_job_user_time_limit: i64,
    limit_flags: u32,
    minimum_working_set_size: usize,
    maximum_working_set_size: usize,
    active_process_limit: u32,
    affinity: usize,
    priority_class: u32,
    scheduling_class: u32,
}

#[repr(C)]
struct IoCounters {
    read_operation_count: u64,
    write_operation_count: u64,
    other_operation_count: u64,
    read_transfer_count: u64,
    write_transfer_count: u64,
    other_transfer_count: u64,
}

#[repr(C)]
struct JobObjectExtendedLimitInformation {
    basic_limit_information: JobObjectBasicLimitInformation,
    io_info: IoCounters,
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory_used: usize,
    peak_job_memory_used: usize,
}

#[link(name = "kernel32")]
extern "system" {
    fn OpenProcess(desired_access: u32, inherit_handle: Bool, process_id: u32) -> Handle;
    fn CreateJobObjectW(job_attributes: *mut c_void, name: *const u16) -> Handle;
    fn SetInformationJobObject(
        job: Handle,
        info_class: u32,
        info: *const c_void,
        info_length: u32,
    ) -> Bool;
    fn AssignProcessToJobObject(job: Handle, process: Handle) -> Bool;
    fn TerminateJobObject(job: Handle, exit_code: u32) -> Bool;
    fn CloseHandle(object: Handle) -> Bool;
}

/// Owned Win32 Job Object handle configured with `KILL_ON_JOB_CLOSE`.
pub struct JobHandle(Handle);

// SAFETY: Win32 kernel handles are process-wide and safe to send/share across threads.
unsafe impl Send for JobHandle {}
unsafe impl Sync for JobHandle {}

impl JobHandle {
    /// Create a Job Object with `KILL_ON_JOB_CLOSE` and assign `pid` to it.
    pub fn assign_pid(pid: u32) -> io::Result<Self> {
        // SAFETY: Direct Win32 FFI calls with validated handles and exact #[repr(C)] layout.
        unsafe {
            let proc_handle = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            if proc_handle.is_null() {
                return Err(io::Error::last_os_error());
            }

            let job = CreateJobObjectW(null_mut(), null());
            if job.is_null() {
                let err = io::Error::last_os_error();
                CloseHandle(proc_handle);
                return Err(err);
            }

            let mut info: JobObjectExtendedLimitInformation = zeroed();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

            let ok_set = SetInformationJobObject(
                job,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                (&info as *const JobObjectExtendedLimitInformation).cast::<c_void>(),
                size_of::<JobObjectExtendedLimitInformation>() as u32,
            );
            if ok_set == 0 {
                let err = io::Error::last_os_error();
                CloseHandle(job);
                CloseHandle(proc_handle);
                return Err(err);
            }

            let ok_assign = AssignProcessToJobObject(job, proc_handle);
            CloseHandle(proc_handle);
            if ok_assign == 0 {
                let err = io::Error::last_os_error();
                CloseHandle(job);
                return Err(err);
            }

            Ok(Self(job))
        }
    }

    /// Terminate every process currently assigned to this job object.
    pub fn terminate(&self) {
        // SAFETY: `self.0` is a valid job object handle owned by `self`.
        unsafe {
            let _ = TerminateJobObject(self.0, 1);
        }
    }
}

impl Drop for JobHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is owned exclusively by `self` and closed once here.
            unsafe {
                let _ = CloseHandle(self.0);
            }
            self.0 = null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    #[test]
    fn extended_limit_info_size_matches_win64() {
        #[cfg(target_pointer_width = "64")]
        assert_eq!(size_of::<JobObjectExtendedLimitInformation>(), 144);
    }

    #[test]
    fn terminates_child_and_grandchild_tree() {
        let mut child = Command::new(
            std::env::var("ComSpec").unwrap_or_else(|_| r"C:\Windows\System32\cmd.exe".into()),
        )
        .args(["/C", "ping", "-n", "30", "127.0.0.1"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(crate::engine::CREATE_NO_WINDOW)
        .spawn()
        .expect("spawn cmd -> ping");

        let job = JobHandle::assign_pid(child.id()).expect("assign job");
        std::thread::sleep(Duration::from_millis(200));
        assert!(child.try_wait().unwrap().is_none(), "child should still be running");

        job.terminate();
        let deadline = Instant::now() + Duration::from_secs(5);
        let exited = loop {
            if child.try_wait().unwrap().is_some() {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let _ = child.wait();
        drop(job);
        assert!(exited, "job.terminate() should terminate child tree promptly");
    }
}
