use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::mem;
use std::ptr;

const MEMORY_SIZE: usize = 4 * 1024 * 1024 * 1024;
const PAGE_SIZE: usize = 4096;

thread_local! {
    static JMP_BUF: UnsafeCell<setjmp::sigjmp_buf> = UnsafeCell::new(unsafe { mem::zeroed() });
    static ALT_STACK: AltStackOwner = AltStackOwner::new(libc::SIGSTKSZ);
}

// This is the signal / fault handler we need to install for running SP1 program.
extern "C" fn our_signal_handler(
    sig: libc::c_int,
    info: *mut libc::siginfo_t,
    _ucontext: *mut c_void,
) {
    // TODO: _ucontext structure contains values of all x86 registers when the fault happens.
    // So in a proper SP1 native executor signal handler, we should do something like
    // TranspilerBackend::save_registers_to_context, so we are saving RISC-V register
    // states back to JIT context.

    // We can peak into fault information. See the following links for more details:
    // https://man7.org/linux/man-pages/man2/sigaction.2.html (general introduction)
    // https://www.chromium.org/chromium-os/developer-library/reference/linux-constants/signals/ (meanings for signo)
    //
    let info: &libc::siginfo_t = unsafe { &*info };
    println!(
        "[In signal handler] Fault address: 0x{:x}, signo: {}, errno: {}, code: {}",
        unsafe { info.si_addr() } as usize,
        info.si_signo,
        info.si_errno,
        info.si_code,
    );

    // In production setup, we should check if current fault is indeed
    // a fault happened inside JIT code. The most straightforward way is to
    // keep the JIT function range somewhere, and check if `si_addr` falls
    // into the JIT region. If so, we know the fault is triggered from our
    // JIT code, and we should handle it. Otherwise, we should propogate the
    // fault to the upper-level default signal handler.
    // For the simple example here, we will just assume current fault is indeed
    // triggered from our JIT code. siglongjmp helps us change control back to
    // the caller of the JIT function.
    let is_jit_fault = true;
    if is_jit_fault {
        // siglongjmp never returns, it switches control flow to where sigsetjmp
        // is called.
        JMP_BUF.with(|buf| {
            unsafe { setjmp::siglongjmp(buf.get() as *mut _, 1) };
        })
    } else {
        // This is never triggered in current example, but just want to show
        // the general code to propogate the fault to upper level.

        // Restore default handler
        let mut sa: libc::sigaction = unsafe { mem::zeroed() };
        sa.sa_sigaction = libc::SIG_DFL;
        unsafe { libc::sigemptyset(&mut sa.sa_mask) };
        unsafe { libc::sigaction(sig, &sa, ptr::null_mut()) };

        // When we return from our signal handler, Linux will invoke default
        // signal handler to process the fault.
    }
}

fn main() {
    // Creates an in-memory anonymous file
    let fd = memfd::MemfdOptions::default()
        .create(uuid::Uuid::new_v4().to_string())
        .expect("Failed to create jit memory");
    fd.as_file()
        .set_len(MEMORY_SIZE as u64)
        .expect("set memfd size!");

    // Creates anonymous memory based on anonymous file
    let mut memory = unsafe {
        memmap2::MmapOptions::new()
            .no_reserve_swap()
            .map_mut(fd.as_file())
            .expect("mmap")
    };
    let memory_start = memory.as_mut_ptr() as usize;

    println!("Memory start address: 0x{:x}", memory_start);

    // Setting page permission for some allocated pages
    {
        use region::{Protection, protect};

        unsafe {
            protect(
                (memory_start + PAGE_SIZE) as *const u8,
                PAGE_SIZE * 4,
                Protection::NONE,
            )
            .expect("mprotect");

            protect(
                (memory_start + PAGE_SIZE * 10) as *const u8,
                PAGE_SIZE * 4,
                Protection::READ,
            )
            .expect("mprotect");

            protect(
                (memory_start + PAGE_SIZE * 20) as *const u8,
                PAGE_SIZE * 4,
                Protection::WRITE,
            )
            .expect("mprotect");

            protect(
                (memory_start + PAGE_SIZE * 30) as *const u8,
                PAGE_SIZE * 4,
                Protection::EXECUTE,
            )
            .expect("mprotect");
        }
    }

    // Before running JIT code, we should setup signal handler.
    {
        let mut sa: libc::sigaction = unsafe { mem::zeroed() };
        // The cast to usize is required for the struct field in libc crate
        sa.sa_sigaction = our_signal_handler as usize;
        sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK | libc::SA_NODEFER;
        unsafe { libc::sigemptyset(&mut sa.sa_mask) };

        assert_eq!(
            unsafe { libc::sigaction(libc::SIGSEGV, &sa, ptr::null_mut()) },
            0
        );
    }

    // Actually accessing memory permissions, those instructions would trap
    // and handled by signal handler. This part maps to:
    // https://github.com/succinctlabs/sp1-wip/blob/b1623fbd2cec2ea96b454071e03b13855382e524/crates/core/jit/src/lib.rs#L362-L364
    {
        // Ensure alt stack exists
        ALT_STACK.with(|_| {});

        JMP_BUF.with(|buf| {
            if unsafe { setjmp::sigsetjmp(buf.get() as *mut _, 1) } == 0 {
                // Here we run JIT code

                // You can tweak this pointer to access other memory regions
                let p = (memory_start + PAGE_SIZE * 2 + 8) as *mut u8;
                println!("[In JIT code] Read value: 0x{:x}", unsafe { p.read() });
                unsafe { p.write(14) };
            } else {
                // The control flow enters here when:
                // * A fault happens in the JIT code
                // * our_signal_handler runs, and siglongjmp is called with 1
                // This is the place we can either instruct SP1 to trap the RISC-V
                // code, or have SP1 throw an error.

                println!("[In native executor] The JIT code triggers a segmentation fault! We can now trap in SP1 or returns an error!");
            }
        });
    }

    // Query non-default page permissions. Useful to minimal/postprocess.rs
    for r in region::query_range(memory_start as *const u8, MEMORY_SIZE).expect("query range") {
        let r = r.expect("fetch region item");
        // Filtering non-default permissions
        // Question: what if a page is initially marked as READ only, but
        // later remarked as READ_WRITE(default permission)? Do we need to track
        // those pages in page_prot_finalize_events? Right now this code only
        // detects non-default permission pages, not pages that are eventually
        // using default permission.
        if r.protection() != region::Protection::READ_WRITE {
            println!(
                "Start: 0x{:x}, len: {}(0x{:x}), permission: {:?}",
                r.as_ptr::<u8>() as usize,
                r.len(),
                r.len(),
                r.protection(),
            );
        }
    }
}

// An RAII style stack wrapper, written by Gemini. This is used so our_signal_handler
// runs in a separate stack from the JIT code. In case the JIT code really messes things
// up, rsp can be an invalid value, having an alternative stack boosts the robustness of
// SP1.
struct AltStackOwner {
    stack_ptr: *mut c_void,
}

impl AltStackOwner {
    fn new(size: usize) -> Self {
        unsafe {
            // 1. Allocate memory for the stack
            let ptr = libc::malloc(size);
            if ptr.is_null() {
                panic!("Failed to allocate alternate stack");
            }

            // 2. Configure the stack_t struct
            // Note: mem::zeroed() is safe for C structs generally
            let mut stack: libc::stack_t = mem::zeroed();
            stack.ss_sp = ptr;
            stack.ss_flags = 0;
            stack.ss_size = size;

            // 3. Register it with the kernel
            if libc::sigaltstack(&stack, ptr::null_mut()) == -1 {
                libc::free(ptr);
                panic!("Failed to register sigaltstack");
            }

            AltStackOwner { stack_ptr: ptr }
        }
    }
}

impl Drop for AltStackOwner {
    fn drop(&mut self) {
        unsafe {
            // Disable the stack (ss_flags = SS_DISABLE)
            let mut stack: libc::stack_t = mem::zeroed();
            stack.ss_flags = libc::SS_DISABLE;

            // Unregister
            libc::sigaltstack(&stack, ptr::null_mut());

            // Free memory
            libc::free(self.stack_ptr);
        }
    }
}
