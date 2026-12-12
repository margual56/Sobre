#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn limit_heap() {
    const LARGE: i32 = 128 * 1024;
    // Setting the thresholds also stops glibc from raising them by itself.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
        libc::mallopt(libc::M_MMAP_THRESHOLD, LARGE);
        libc::mallopt(libc::M_TRIM_THRESHOLD, LARGE);
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn return_unused() {
    unsafe {
        libc::malloc_trim(0);
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn limit_heap() {}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn return_unused() {}
