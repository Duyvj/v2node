//! `v2node-core-rs --socket <path>`: the v2node data plane built on shoes.

#[cfg(not(any(target_env = "msvc", target_os = "ios", target_os = "android")))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// A node sits idle between bursts of connections: let jemalloc return freed pages from a
/// background thread instead of only when a later allocation happens to tick its decay.
#[cfg(not(any(target_env = "msvc", target_os = "ios", target_os = "android")))]
#[allow(non_upper_case_globals)]
#[unsafe(export_name = "_rjem_malloc_conf")]
pub static malloc_conf: &[u8] = b"background_thread:true,dirty_decay_ms:5000,muzzy_decay_ms:5000\0";

fn main() {
    let mut args = std::env::args_os().skip(1);
    if args
        .next()
        .is_some_and(|arg| arg == "--version" || arg == "version")
        && args.next().is_none()
    {
        println!(
            "v2node-core-rs {}",
            option_env!("V2NODE_VERSION").unwrap_or("TempVersion")
        );
        return;
    }

    #[cfg(unix)]
    shoes::v2node::main();
    #[cfg(not(unix))]
    {
        eprintln!("v2node-core-rs needs Unix sockets");
        std::process::exit(2);
    }
}
