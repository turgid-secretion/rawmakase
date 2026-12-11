//! Times Read Metadata from Files on a folder of photos with develop sidecars,
//! and what recording a "From Metadata" History step on every photo at read
//! time would add. Not for merging: a measurement for a design question.
//!
//! cargo run --release -p rawmakase-app --example bench_read_metadata -- \
//!     <folder> [data dir with camera-profiles] [work dir]
use anyhow::{Context, Result};
use rawmakase_app::app::library::sync::SyncTarget;
use rawmakase_app::catalog::{Catalog, EditToSave, HistoryUpdate, PhotoId, SavedHistory};
use rawmakase_app::edit_session::history::{History, Step};
use rawmakase_app::model::recipe::Recipe;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

static WHOLE: AtomicUsize = AtomicUsize::new(0);
/// Nanoseconds spent in each part of `convert`, summed over workers.
static PARTS: [AtomicUsize; 5] = [const { AtomicUsize::new(0) }; 5];
const PART_NAMES: [&str; 5] = ["capture", "header", "profiles", "camera look", "resolve"];
fn timed<T>(part: usize, f: impl FnOnce() -> T) -> T {
    let t = Instant::now();
    let r = f();
    PARTS[part].fetch_add(t.elapsed().as_nanos() as usize, Ordering::Relaxed);
    r
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let folder = PathBuf::from(args.get(1).context("folder")?);
    let data_dirs: Vec<PathBuf> = args
        .get(2)
        .filter(|a| !a.is_empty())
        .map(PathBuf::from)
        .into_iter()
        .collect();
    let work = args
        .get(3)
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = tempfile::tempdir_in(&work)?;
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    println!("cores {cores}, folder {}", folder.display());

    let mut catalog = Catalog::create(&dir.path().join("Bench.rawmakase"))?;
    let t = Instant::now();
    let added = catalog.add_folder(&folder)?;
    let photos: Vec<(PhotoId, PathBuf)> = catalog
        .photos()?
        .into_iter()
        .filter(|p| p.master.is_none())
        .map(|p| (p.id, p.path))
        .collect();
    let ids: Vec<PhotoId> = photos.iter().map(|p| p.0).collect();
    let n = photos.len();
    report("add folder (reads sidecars)", added, t);

    let libraries = rawmakase_app::libraries::Libraries::new(&data_dirs, None);
    let defaults = std::sync::Arc::new(rawmakase_app::raw_defaults::DevelopDefaults::default());

    // Every photo gets a RAWmakase edit of its own first, so a read has an edit
    // to replace, as after editing in RAWmakase.
    let t = Instant::now();
    let identities: Vec<_> = photos
        .iter()
        .map(|(_, p)| rawmakase_app::storage::Identity::read(p))
        .collect::<Result<_, _>>()?;
    let own = Recipe {
        exposure: 0.1,
        ..Recipe::default()
    };
    let export = Default::default();
    let edits: Vec<EditToSave> = photos
        .iter()
        .zip(&identities)
        .map(|((id, path), identity)| EditToSave {
            id: *id,
            original: path.into(),
            source: identity,
            recipe: &own,
            export: &export,
            history: HistoryUpdate::Keep,
        })
        .collect();
    catalog.save_edits(&edits)?;
    report("setup: save an edit on every photo", n, t);

    // 1. Read Metadata from Files as it is today: read every file, replace the
    // edits with the files' settings, unconverted.
    // The files are read on one background thread, as the app's worker does.
    let t = Instant::now();
    let mut reads = Vec::new();
    let mut unreadable = 0;
    for (id, path) in &photos {
        let (read, report) =
            rawmakase_app::catalog::reread_file_metadata(path, rawmakase_app::photo::raw_xmp);
        unreadable += report.unreadable.len();
        if let Some(read) = read {
            reads.push((*id, path.clone(), read));
        }
    }
    report("1a. read files (one thread, as the app)", n, t);
    println!("   unreadable: {unreadable}");
    // Then written in one transaction, with the edit rows copied before and
    // after for Undo, as the app does.
    let t = Instant::now();
    let before = catalog.edit_row_snapshots(&ids)?;
    catalog.apply_file_metadata(&reads, &[], rawmakase_app::catalog::Merge::Overwrite, None)?;
    let after = catalog.edit_row_snapshots(&ids)?;
    report("1b. write to the catalog, with Undo copies", n, t);
    println!(
        "   edits replaced: {}",
        before.iter().zip(&after).filter(|(b, a)| b != a).count()
    );

    // 2. Converting each photo's settings from its file, in parallel as Sync
    // prepares photos: a RAW's header and its camera profiles.
    let t = Instant::now();
    let targets: Vec<SyncTarget> = photos
        .iter()
        .map(|(id, path)| SyncTarget {
            id: *id,
            path: path.clone(),
            name: path.file_name().unwrap().to_string_lossy().into(),
        })
        .collect();
    // The edit records are read first, as Sync reads them, and each photo
    // worked out on a worker as `sync::starting_recipe` does it.
    let records: Vec<_> = targets
        .iter()
        .map(|t| catalog.edit_record(t.id))
        .collect::<Result<_, _>>()?;
    let slots: Vec<Mutex<Option<Result<Recipe>>>> = (0..n).map(|_| Mutex::new(None)).collect();
    let next = AtomicUsize::new(0);
    let workers = cores.clamp(1, 8).min(n);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= n {
                        break;
                    }
                    let r = convert(&records[i], &targets[i].path, &defaults, &libraries);
                    *slots[i].lock().unwrap() = Some(r);
                }
            });
        }
    });
    let converted: Vec<Result<Recipe>> = slots
        .into_iter()
        .map(|s| s.into_inner().unwrap().unwrap())
        .collect();
    let failed = converted.iter().filter(|r| r.is_err()).count();
    report(&format!("2. convert, {workers} workers"), n, t);
    println!(
        "   read whole file (no exposure in header): {}",
        WHOLE.load(Ordering::Relaxed)
    );
    for (name, part) in PART_NAMES.iter().zip(&PARTS) {
        println!(
            "   {name}: {:.2} s of worker time",
            part.load(Ordering::Relaxed) as f64 / 1e9
        );
    }
    if let Some(Err(e)) = converted.iter().find(|r| r.is_err()) {
        println!("   failed: {failed}, first: {e:#}");
    }

    // 3. Each photo's History with a "From Metadata" step after its own, saved
    // in one transaction with the converted settings.
    let t = Instant::now();
    let mut prepared = Vec::new();
    for ((id, _), recipe) in photos.iter().zip(&converted) {
        let Ok(after) = recipe else { continue };
        let saved = catalog
            .load_history(*id)
            .readable()
            .ok()
            .flatten()
            .unwrap_or_else(|| SavedHistory {
                origin: own.clone(),
                steps: Vec::new(),
                applied: 0,
            });
        let mut history = History::restored(saved, &own);
        let mut current = own.clone();
        history.set(after, &mut current, Step::new("From Metadata", ""));
        prepared.push((*id, after.clone(), history.saved(&current)));
    }
    report("3a. History step built", prepared.len(), t);
    let t = Instant::now();
    let edits: Vec<EditToSave> = prepared
        .iter()
        .map(|(id, recipe, history)| {
            let i = photos.iter().position(|p| p.0 == *id).unwrap();
            EditToSave {
                id: *id,
                original: (&photos[i].1).into(),
                source: &identities[i],
                recipe,
                export: &export,
                history: HistoryUpdate::Replace(history),
            }
        })
        .collect();
    catalog.save_edits(&edits)?;
    report("3b. saved, one transaction", edits.len(), t);
    Ok(())
}

fn report(what: &str, n: usize, t: Instant) {
    let s = t.elapsed().as_secs_f64();
    println!(
        "{what}: {n} photos in {s:.2} s ({:.1}/s)",
        n as f64 / s.max(1e-9)
    );
}

/// A photo's settings as Develop would open it with them: the body of
/// [`rawmakase_app::app::library::sync::starting_recipe`], without the catalog.
fn convert(
    record: &rawmakase_app::edits::EditRecord,
    path: &std::path::Path,
    defaults: &std::sync::Arc<rawmakase_app::raw_defaults::DevelopDefaults>,
    libraries: &rawmakase_app::libraries::Libraries,
) -> Result<Recipe> {
    let start = timed(0, || {
        rawmakase_app::edits::Start::capture(record, path, defaults.clone())
    })?;
    // As `starting_recipe`: the header, else the whole file.
    let metadata = timed(1, || -> Result<_> {
        Ok(
            match rawmakase_app::photo::source_metadata(path, &libraries.lenses) {
                Ok(m) => m,
                Err(_) => {
                    WHOLE.fetch_add(1, Ordering::Relaxed);
                    rawmakase_app::photo::open_source(
                        path,
                        &libraries.lenses,
                        rawmakase_cancel::Cancel::NEVER,
                    )?
                    .metadata()
                    .clone()
                }
            },
        )
    })?;
    let (profiles, _) = timed(2, || libraries.profiles.installed(&metadata));
    let profiles = timed(3, || {
        rawmakase_app::camera_look::with_default(
            path,
            &libraries.lenses,
            &libraries.fits,
            &metadata,
            profiles,
            rawmakase_cancel::Cancel::NEVER,
        )
    });
    Ok(timed(4, || start.resolve(&metadata, &profiles))?.recipe)
}
