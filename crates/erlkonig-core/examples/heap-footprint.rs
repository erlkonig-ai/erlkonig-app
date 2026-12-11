//! Scratch-only allocator measurement. Run in a fresh process for each arena setting.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[path = "../src/runtime/heap.rs"]
mod heap;
#[path = "../src/runtime/shared_pile.rs"]
mod shared_pile;
use faculties::archive_bm25::ArchiveTextBm25Mapping;
use faculties::schemas::blockdag::content_fact;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use trible::maintenance::{Driver, SuccinctBackend, Target};
use triblespace::core::{
    collection::CollectionStoreExt,
    repo::{SnapshotSource, StorageClose, StorageFlush, pile::Pile},
};
use triblespace::prelude::*;

struct Counted;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
fn allocated(bytes: usize) {
    PEAK.fetch_max(LIVE.fetch_add(bytes, Relaxed) + bytes, Relaxed);
}
unsafe impl GlobalAlloc for Counted {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            allocated(l.size());
        }
        p
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(l) };
        if !p.is_null() {
            allocated(l.size());
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) };
        LIVE.fetch_sub(l.size(), Relaxed);
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        let q = unsafe { System.realloc(p, l, n) };
        if !q.is_null() {
            if n >= l.size() {
                allocated(n - l.size());
            } else {
                LIVE.fetch_sub(l.size() - n, Relaxed);
            }
        }
        q
    }
}
#[global_allocator]
static ALLOC: Counted = Counted;
struct Sample {
    live: usize,
    anonymous_kib: usize,
}
fn sample(label: &str) -> Sample {
    let live = LIVE.load(Relaxed);
    let peak = PEAK.load(Relaxed);
    let smaps = std::fs::read_to_string("/proc/self/smaps_rollup").unwrap();
    let anon = smaps.lines().find(|l| l.starts_with("Anonymous:")).unwrap();
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        let info = unsafe { libc::mallinfo2() };
        println!(
            "HEAP {label} live_bytes={live} peak_live_bytes={peak} {anon} arena_bytes={} glibc_live={} glibc_free={} mmap_bytes={}",
            info.arena, info.uordblks, info.fordblks, info.hblkhd
        );
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    println!("HEAP {label} live_bytes={live} peak_live_bytes={peak} {anon}");
    Sample {
        live,
        anonymous_kib: anon.split_whitespace().nth(1).unwrap().parse().unwrap(),
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn trim(label: &str) {
    let started = std::time::Instant::now();
    let released = heap::reclaim();
    println!(
        "TRIM {label} released={released} elapsed_us={}",
        started.elapsed().as_micros()
    );
}
fn main() -> anyhow::Result<()> {
    let qualify = std::env::args().any(|arg| arg == "qualify");
    // Start the identical executable afresh: glibc reads arena settings before main.
    if std::env::args().nth(1).as_deref() != Some("child") {
        for arenas in [None, Some("2")] {
            let mut cmd = std::process::Command::new(std::env::current_exe()?);
            cmd.arg("child").env_remove("MALLOC_ARENA_MAX");
            if qualify {
                cmd.arg("qualify");
            }
            if let Some(value) = arenas {
                cmd.env("MALLOC_ARENA_MAX", value);
            }
            println!("ARM MALLOC_ARENA_MAX={arenas:?}");
            anyhow::ensure!(cmd.status()?.success(), "measurement child failed");
        }
        return Ok(());
    }
    let pool = rayon::ThreadPoolBuilder::new().num_threads(4).build()?;
    pool.install(|| -> anyhow::Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let signer = ed25519_dalek::SigningKey::from_bytes(&[97; 32]);
        sample("baseline");
        for cycle in 0..3 {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("scratch.pile");
            std::fs::File::create(&path)?;
            let mut pile = Pile::open_as(&path, signer.verifying_key())?;
            let root = pile.collection(
                "allocator measurement",
                faculties::collection_names::private_policy(signer.verifying_key()),
            )?;
            let index = pile.attach(root, ArchiveTextBm25Mapping)?;
            let mut node = erlkonig_core::node_store::NodeStore::open(&path, signer.clone())?;
            let mut pile = shared_pile::SharedPile::new(pile);
            let mut peer = triblespace_net::peer::Peer::local(pile.clone());
            peer.activate_collection(root.handle());
            let mut driver =
                Driver::new([Target::Handle(index.handle())], true, SuccinctBackend::Cpu)?
                    .with_registered(faculties::maintenance::cpu_mappings());
            for batch in 0..8 {
                let started = std::time::Instant::now();
                let mut facts = Fragment::empty();
                for doc in 0..4096 {
                    let text = (0..96)
                        .map(|w| format!("term{batch}_{doc}_{w} "))
                        .collect::<String>();
                    facts += entity! { content_fact::payload: text };
                }
                pile.commit(root, &signer, facts)?;
                let pass = runtime.block_on(driver.tick(&mut pile, &signer, &mut |_| {}))?;
                anyhow::ensure!(
                    pass.is_some_and(|p| p.failures == 0 && p.published > 0),
                    "maintenance made no successful publication: {pass:?}"
                );
                println!("PASS cycle{cycle}/batch{batch} {pass:?}");
                peer.try_refresh()?;
                node.poll_config()?;
                sample(&format!("cycle{cycle}/batch{batch}"));
                println!(
                    "TIME cycle{cycle}/batch{batch} elapsed_ms={}",
                    started.elapsed().as_millis()
                );
            }
            pile.flush()?;
            let retained = pile.snapshot()?;
            sample(&format!("cycle{cycle}/before_drop"));
            // First two cycles preserve the exact drop -> trim comparison.
            // The final cycle also asks whether free pages return while the
            // Driver, Peer and NodeStore are still alive.
            if cycle == 2 {
                #[cfg(all(target_os = "linux", target_env = "gnu"))]
                trim("live");
                sample(&format!("cycle{cycle}/live_after_trim"));
            }
            drop(driver);
            drop(retained);
            drop(pile);
            peer.shutdown_and_join()?;
            peer.close()?;
            sample(&format!("cycle{cycle}/after_session_drop_node_retained"));
            node.close()?;
            drop(dir);
            let dropped = sample(&format!("cycle{cycle}/after_drop"));
            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            trim("after_drop");
            let trimmed = sample(&format!("cycle{cycle}/after_trim"));
            if qualify {
                anyhow::ensure!(
                    dropped.live == trimmed.live,
                    "trim changed live Rust allocation count"
                );
                // The first two cycles retain fragmented free pages until this
                // point. A planted no-op must fail the OS observation, not a
                // mocked allocator call. Cycle 2 has already trimmed while live.
                if cycle < 2 {
                    anyhow::ensure!(
                        trimmed.anonymous_kib * 2 < dropped.anonymous_kib,
                        "reclaim did not release this fixture's free pages: {} -> {} KiB",
                        dropped.anonymous_kib,
                        trimmed.anonymous_kib
                    );
                }
            }
        }
        Ok(())
    })
}
