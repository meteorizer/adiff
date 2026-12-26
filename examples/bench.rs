//! Times the engine on real files or on generated ones:
//!
//!     cargo run --release --example bench -- LEFT RIGHT
//!     cargo run --release --example bench -- --generate DIR MEGABYTES

use std::{
    fs::File,
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    time::Instant,
};

use adiff::{
    diff::{Alignment, Ignore, compare},
    load::{Progress, open, save},
};

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args[0] == "--generate" {
        return generate(Path::new(&args[1]), args[2].parse()?);
    }
    let paths: Vec<PathBuf> = args[..2].iter().map(PathBuf::from).collect();
    let time = |label: &str, since: Instant| {
        println!(
            "{label:<28}{:>10.2} ms",
            since.elapsed().as_secs_f64() * 1e3
        );
    };

    let t = Instant::now();
    let opened = [open(&paths[0], None)?, open(&paths[1], None)?];
    let previews = opened.each_ref().map(|o| o.preview());
    time("open + preview", t);
    std::hint::black_box(previews);

    let progress = Progress::default();
    let t = Instant::now();
    let (mut a, ha) = opened[0].index(&progress)?;
    let (b, hb) = opened[1].index(&progress)?;
    time("index both", t);

    let t = Instant::now();
    let hunks = compare([&a, &b], [Some(ha), Some(hb)], Ignore::default(), &progress)?;
    let mut map = Alignment::new(hunks, [&a, &b]);
    time("compare", t);
    println!(
        "{} + {} lines, {} + {} blocks, {} hunks",
        a.line_count(),
        b.line_count(),
        a.blocks().len(),
        b.blocks().len(),
        map.hunks().len()
    );

    let middle = a.line_count() / 2;
    for label in ["first edit", "second edit"] {
        let t = Instant::now();
        let r = a.edit((middle, 0), (middle, 0), b"x");
        map.apply(0, r.change, [&a, &b], Ignore::default());
        time(label, t);
    }
    let t = Instant::now();
    for i in 0..1000 {
        let row = map.row(map.row_count() / 1000 * i);
        std::hint::black_box((
            row.lines[0].map(|l| a.line(l)),
            row.lines[1].map(|l| b.line(l)),
        ));
    }
    time("1000 random rows", t);

    if args.get(2).is_some_and(|a| a == "--save") {
        let out = paths[0].with_extension("saved");
        let t = Instant::now();
        save(&a, opened[0].container, &out)?;
        time("save", t);
        std::fs::remove_file(out)?;
    }
    Ok(())
}

/// Two log-like files with changed, inserted and deleted lines.
fn generate(dir: &Path, megabytes: u64) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut a = BufWriter::with_capacity(1 << 20, File::create(dir.join("left.log"))?);
    let mut b = BufWriter::with_capacity(1 << 20, File::create(dir.join("right.log"))?);
    let mut state = 42u64;
    let (mut written, mut n) = (0, 0u64);
    while written < megabytes << 20 {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let r = state >> 20;
        let line = format!(
            "2026-12-26T10:{:02}:{:02}.{:03} [worker-{}] INFO request id={n} path=/api/v1/items/{} status=200\n",
            n / 60000 % 60,
            n / 1000 % 60,
            n % 1000,
            r % 16,
            r % 100_000
        );
        match r % 50_000 {
            0 => b.write_all(line.replace("status=200", "status=503").as_bytes())?,
            1 => {}
            2 => {
                b.write_all(line.as_bytes())?;
                b.write_all(b"2026-12-26T10:00:00.000 [main] WARN inserted line\n")?;
            }
            _ => b.write_all(line.as_bytes())?,
        }
        a.write_all(line.as_bytes())?;
        written += line.len() as u64;
        n += 1;
    }
    Ok(())
}
