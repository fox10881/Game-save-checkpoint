//! Measure the TRUE live size of the parsed manifest: parse, purge the
//! parser's transient garbage with mi_collect, measure again.

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[path = "../src/manifest.rs"]
mod manifest;
#[path = "../src/i18n.rs"]
mod i18n;

unsafe extern "C" {
    fn mi_collect(force: bool);
}

type BOOL = i32;
#[repr(C)]
#[allow(non_snake_case)]
struct PROCESS_MEMORY_COUNTERS {
    cb: u32,
    PageFaultCount: u32,
    PeakWorkingSetSize: usize,
    WorkingSetSize: usize,
    QuotaPeakPagedPoolUsage: usize,
    QuotaPagedPoolUsage: usize,
    QuotaPeakNonPagedPoolUsage: usize,
    QuotaNonPagedPoolUsage: usize,
    PagefileUsage: usize,
    PeakPagefileUsage: usize,
}
unsafe extern "system" {
    fn GetProcessMemoryInfo(
        process: *mut core::ffi::c_void,
        counters: *mut PROCESS_MEMORY_COUNTERS,
        cb: u32,
    ) -> BOOL;
    fn GetCurrentProcess() -> *mut core::ffi::c_void;
}

fn mem_mb() -> (usize, usize) {
    unsafe {
        let mut c: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) != 0 {
            (c.PagefileUsage / 1048576, c.WorkingSetSize / 1048576)
        } else {
            (0, 0)
        }
    }
}

fn main() {
    let dir = std::path::PathBuf::from(r"D:\Game save CHECKPOINT\cache");
    let yaml = std::fs::read_to_string(dir.join("manifest.yaml")).unwrap();
    let (p0, _) = mem_mb();
    println!("baseline before parse: {p0}MB private");
    let m = manifest::Manifest::parse(&yaml).unwrap();
    drop(yaml);
    unsafe { mi_collect(true) };
    let (p1, _) = mem_mb();
    println!("parsed manifest LIVE size: {}MB private (after purging parser garbage)", p1);
    drop(m);
    unsafe { mi_collect(true) };
    let (p2, _) = mem_mb();
    println!("after drop+collect: {p2}MB private");
}
