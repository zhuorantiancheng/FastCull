//! Exercise the actual decoding queue without a window or texture upload.
//! Pass at least three distinct photos. The centre frame is deliberately
//! uncached, with both neighbours requested as in the 100% view.
#[cfg(not(test))]
#[path = "../src/cache.rs"]
#[allow(dead_code)]
mod cache;

#[cfg(not(test))]
fn main() -> anyhow::Result<()> {
    use anyhow::{Context, ensure};
    use fastcull::imaging::Level;
    use std::{path::PathBuf, sync::Arc, thread, time::Duration, time::Instant};

    let files: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    ensure!(files.len() >= 3, "pass three or more photos");
    let total = files.len();
    let pool = cache::Pool::new(Arc::new(files), Default::default(), None);
    let wait = |index| -> anyhow::Result<()> {
        let start = Instant::now();
        loop {
            if let Some(d) = pool.take_decoded_for(&[index]) {
                let (_, pixels) = d.result.map_err(anyhow::Error::msg)?;
                if d.task.level == Level::Full {
                    println!(
                        "frame={index} size={:?} decode_ms={:.2} wait_ms={:.2}",
                        pixels.size,
                        d.ms,
                        start.elapsed().as_secs_f64() * 1000.
                    );
                    return Ok(());
                }
            }
            ensure!(start.elapsed() < Duration::from_secs(30), "decode timeout");
            thread::sleep(Duration::from_millis(1));
        }
    };
    for centre in (1..total - 1).step_by(3) {
        pool.navigate(centre);
        pool.request(centre, Level::Full);
        pool.request(centre + 1, Level::Full);
        pool.request(centre - 1, Level::Full);
        wait(centre)?;
        // Simulate inspecting focus, then let the filmstrip publish a small
        // result. It must neither evict the full frame nor get starved by it.
        thread::sleep(Duration::from_millis(1000));
        pool.request(centre, Level::Thumb);
        thread::sleep(Duration::from_millis(150));
        let thumb = pool.take_decoded_for(&[]).is_some_and(|d| d.result.is_ok());
        let mut ready = 0;
        for neighbour in [centre + 1, centre - 1] {
            pool.navigate(neighbour);
            if let Some(d) = pool.take_decoded_for(&[neighbour]) {
                d.result.map_err(anyhow::Error::msg).context("prefetch")?;
                ready += 1;
            } else {
                pool.request(neighbour, Level::Full);
                wait(neighbour)?;
            }
        }
        println!("centre={centre} ready={ready}/2 thumbnail={thumb}");
    }
    Ok(())
}
