//! Title, caption, note, creator, copyright, location and keyword changes made in
//! the Metadata and Keywording panels: to every photo selected in the Grid,
//! else to the active one. Each is one transaction where it can be, and one
//! command for the shared undo log, which puts back each photo's rows as they
//! were, absent ones included.
use super::core::LibraryCore;
use super::place::Place;
use super::undo_commands::Metadata;
use crate::app::formatting::plural;
use crate::catalog::{EditRowSnapshot, MetadataSnapshot, PhotoId};
use crate::metadata::TextField;
use anyhow::{Result, ensure};

/// What one photo's files hold, as Read Metadata from Files reads them.
type FilesRead = (
    Option<crate::catalog::FileMetadata>,
    crate::catalog::SidecarReport,
);

/// What Read Metadata from Files works out a file's develop settings with, as
/// Develop opens a photo: the installed camera profiles and lens data, and the
/// raw defaults.
#[derive(Clone)]
struct Converting {
    libraries: crate::libraries::Libraries,
    defaults: std::sync::Arc<crate::raw_defaults::DevelopDefaults>,
    /// Where the catalog's Histories resolve their profiles.
    assets: crate::storage::recipe_assets::SharedSource,
}

/// A photo's edit as it was when the read started, and the edit its file's
/// develop settings give it, both as Develop would open them.
struct Converted {
    /// The file the settings were worked out for.
    identity: crate::storage::Identity,
    before: crate::edits::Resolved,
    /// None when the file's settings are those the photo's edit was last read
    /// from: they are then the last read's step, while it is the History's last.
    after: Option<crate::model::recipe::Recipe>,
    /// The file's settings not rendered yet, when they were worked out.
    warnings: Vec<String>,
    /// The photo's edit stamp ([`crate::catalog::Catalog::edit_stamp`]) when
    /// `before` was read: edited since (an unsaved Develop edit saved before the
    /// read is written, say), it is worked out again with what follows.
    stamp: u64,
    /// The photo's History as stored when `before` was read.
    history: Option<Vec<u8>>,
    /// The edit and History the read saves, prepared from `before` and
    /// `history`: taken only while both are still the photo's.
    ready: Option<crate::catalog::PreparedEdit>,
    metadata: crate::camera_data::Metadata,
    profiles: Vec<std::sync::Arc<crate::camera_profiles::CameraProfile>>,
    defaults: std::sync::Arc<crate::raw_defaults::DevelopDefaults>,
}

/// What the read worker gives for one photo: what its files hold, the location
/// its camera's EXIF gives when its XMP has none, and its develop settings
/// worked out, when it has any.
type PhotoRead = (
    FilesRead,
    Option<crate::metadata::Location>,
    Option<Result<Converted, String>>,
);

/// The History step a read adds to each photo whose file has develop settings.
const FROM_METADATA: &str = "From Metadata";

/// What a photo's edit was when the read started, to work out its settings from.
struct Started {
    id: PhotoId,
    record: crate::edits::EditRecord,
    stamp: u64,
    history: Option<Vec<u8>>,
}

/// `saved` (none: the History is the edit alone) with a "From Metadata" step
/// from `before` to `after` on top, as a read leaves it.
fn with_step(
    saved: Option<crate::catalog::SavedHistory>,
    before: &crate::model::recipe::Recipe,
    after: &crate::model::recipe::Recipe,
) -> crate::catalog::SavedHistory {
    let saved = saved.unwrap_or_else(|| crate::catalog::SavedHistory {
        origin: before.clone(),
        steps: Vec::new(),
        applied: 0,
    });
    let mut history = crate::edit_session::history::History::restored(saved, before);
    let mut current = before.clone();
    history.set_always(
        after,
        &mut current,
        crate::edit_session::history::Step::new(FROM_METADATA, ""),
    );
    history.saved(&current)
}

/// Whether `packet` is not what the photo's edit `record` was last read from.
fn unread(record: &crate::edits::EditRecord, packet: &str) -> bool {
    record.recipe.is_none() || record.lightroom.as_deref() != Some(packet)
}

/// What the last read worked out, while its step is the History's last:
/// settings unchanged in the file since are the same.
fn last_read(saved: Option<&crate::catalog::SavedHistory>) -> Option<crate::model::recipe::Recipe> {
    let h = saved?;
    let last = h.steps.last()?;
    (h.applied == h.steps.len() && last.name == FROM_METADATA).then(|| last.recipe.clone())
}

/// Works out the develop settings `packet` give the photo at `path`, and its
/// edit before, from `started`, as Develop opens a photo not open
/// ([`super::sync::starting_recipe`]): a RAW's header is all that is read,
/// unless it lacks what the settings need.
fn convert(
    path: &std::path::Path,
    packet: &str,
    started: &Started,
    converting: &Converting,
) -> Result<Converted> {
    let identity = crate::storage::Identity::read(path)?;
    let lenses = &converting.libraries.lenses;
    let cancel = rawmakase_cancel::Cancel::NEVER;
    let metadata = match crate::photo::source_metadata(path, lenses) {
        Ok(metadata) => metadata,
        Err(_) => crate::photo::open_source(path, lenses, cancel)?
            .metadata()
            .clone(),
    };
    let (profiles, _) = converting.libraries.profiles.installed(&metadata);
    let profiles = crate::camera_look::with_default(
        path,
        lenses,
        &converting.libraries.fits,
        &metadata,
        profiles,
        cancel,
    );
    let Started {
        id,
        record,
        stamp,
        history,
    } = started;
    let before = crate::edits::Start::capture(record, path, converting.defaults.clone())?
        .resolve(&metadata, &profiles)?;
    let mut warnings = Vec::new();
    let after = if unread(record, packet) {
        let resolved =
            crate::edits::Start::Lightroom(packet.to_owned()).resolve(&metadata, &profiles)?;
        warnings = resolved.warnings;
        Some(resolved.recipe)
    } else {
        None
    };
    // The edit saved, its History packed, here rather than while the read is
    // written. A History this release can't read is left to that write.
    let ready = (|| {
        let saved = match history {
            None => None,
            Some(data) => match crate::catalog::decode_history(data, &converting.assets) {
                crate::catalog::StoredHistory::Saved(h) => Some(*h),
                crate::catalog::StoredHistory::None => None,
                _ => return None,
            },
        };
        let after = match after.clone().or_else(|| last_read(saved.as_ref())) {
            Some(after) => after,
            None => {
                let resolved = crate::edits::Start::Lightroom(packet.to_owned())
                    .resolve(&metadata, &profiles)
                    .ok()?;
                warnings = resolved.warnings;
                resolved.recipe
            }
        };
        let history = with_step(saved, &before.recipe, &after);
        crate::catalog::PreparedEdit::new(&crate::catalog::EditToSave {
            id: *id,
            original: path.into(),
            source: &identity,
            recipe: &after,
            export: &before.export,
            history: crate::catalog::HistoryUpdate::Replace(&history),
        })
        .ok()
    })();
    Ok(Converted {
        identity,
        before,
        after,
        warnings,
        stamp: *stamp,
        history: history.clone(),
        ready,
        metadata,
        profiles,
        defaults: converting.defaults.clone(),
    })
}

/// Read Metadata from Files while its files are being read.
pub struct Reread {
    /// What each photo's files hold, with the location its camera's EXIF
    /// gives when its XMP has none.
    reader: crate::catalog_session::background::Reader<PhotoRead>,
    paths: std::collections::HashMap<PhotoId, std::path::PathBuf>,
    read: Vec<(PhotoId, std::path::PathBuf, crate::catalog::FileMetadata)>,
    /// Each photo's develop settings, worked out, or why they couldn't be.
    converted: std::collections::HashMap<PhotoId, Result<Converted, String>>,
    /// The locations cameras' EXIF gave, for the photos without one.
    locations: Vec<(PhotoId, crate::metadata::Location)>,
    report: crate::catalog::SidecarReport,
    place: Place,
    /// The session's structural generation it started under: what it read
    /// is dropped once the catalog was read again meanwhile, as a photo's
    /// id may name another by then.
    generation: u64,
    /// How many times all face data had been deleted when it started
    /// ([`crate::catalog::Catalog::face_data_deletions`]): deleted since, the files'
    /// face regions are left out.
    deletions: i64,
    /// All background file reads have arrived and are waiting to commit.
    done: bool,
    /// Frames drawn since `done`: the status line says the read is being
    /// written before the frame that writes it, which draws nothing until done.
    shown: u8,
}

pub use super::undo_commands::DescriptiveCommand;

pub use crate::catalog_session::DescriptiveEdit;

/// Keywords typed as Lightroom takes them, separated by commas: a child
/// before its parents, "Child < Parent"; or, when an entry has a ">", its
/// parents first, "Parent > Child"; and either way any name may itself be a
/// path, top first, "Parent|Child". Returns their paths, top first.
pub fn parse_keywords(text: &str) -> Result<Vec<Vec<String>>> {
    text.split(',')
        .filter(|entry| !entry.trim().is_empty())
        .map(parse_keyword)
        .collect()
}

/// One keyword typed, as [`parse_keywords`] takes each: its path, top first.
pub fn parse_keyword(entry: &str) -> Result<Vec<String>> {
    let levels: Vec<&str> = if entry.contains('>') {
        entry.split('>').collect()
    } else {
        entry.split('<').rev().collect()
    };
    let path: Vec<String> = levels
        .into_iter()
        .flat_map(|level| level.split('|'))
        .map(|name| name.trim().to_string())
        .collect();
    ensure!(
        path.iter().all(|name| !name.is_empty()),
        "A keyword needs a name: \"{}\"",
        entry.trim()
    );
    Ok(path)
}

impl LibraryCore {
    /// Makes `edit` to the photos given and hands it to the undo log.
    pub fn edit_descriptive(&mut self, ids: &[PhotoId], edit: DescriptiveEdit) -> Result<()> {
        self.edit_descriptive_at(ids, edit, None)
    }
    /// `edit_descriptive`, for an edit that belongs to `place`, where it was
    /// typed, rather than where the Library is now; undo returns there.
    pub fn edit_descriptive_at(
        &mut self,
        ids: &[PhotoId],
        edit: DescriptiveEdit,
        place: Option<Place>,
    ) -> Result<()> {
        let ids: Vec<PhotoId> = ids
            .iter()
            .copied()
            .filter(|id| self.photo(*id).is_some())
            .collect();
        if ids.is_empty() {
            return Ok(());
        }
        let place_before = place.clone().unwrap_or_else(|| self.place());
        let text_name = |field| match field {
            TextField::Title => "Title",
            TextField::Caption => "Caption",
            TextField::Copyright => "Copyright",
        };
        let what = match &edit {
            DescriptiveEdit::Text(field, _) => text_name(*field).to_string(),
            DescriptiveEdit::Creators(_) => "Creator".into(),
            DescriptiveEdit::ClearLocation => "Location cleared".into(),
            DescriptiveEdit::AddKeywords(_) => "Keywords added".into(),
            DescriptiveEdit::AddKeyword(_) => "Keyword added".into(),
            DescriptiveEdit::RemoveKeyword(_) => "Keyword removed".into(),
            DescriptiveEdit::ShiftCapture(_) => "Capture time".into(),
            DescriptiveEdit::Note(_) => "Note".into(),
            DescriptiveEdit::Fields { texts, note } => texts
                .iter()
                .map(|(field, _)| text_name(*field))
                .chain(note.as_ref().map(|_| "Note"))
                .collect::<Vec<_>>()
                .join(", "),
        };
        let resort = matches!(edit, DescriptiveEdit::ShiftCapture(_));
        let crate::catalog_session::DescriptiveChange {
            before,
            after,
            listed,
        } = self.session.edit_descriptive(&ids, edit)?;
        if resort {
            self.resort_by_capture_time();
        }
        self.filter();
        if before == after {
            return listed;
        }
        let summary = match ids.len() {
            1 => what,
            n => format!("{n} photos · {what}"),
        };
        self.messages.note(summary.clone());
        self.changes.descriptive.push(DescriptiveCommand::new(
            crate::app::shell::undo_log::sequence(),
            before,
            after,
            place_before,
            place.unwrap_or_else(|| self.place()),
            summary,
        ));
        self.ui_signals.fields_reload = true;
        // Recorded first: a change saved is one undo can reverse, even if
        // what is shown can't be read again.
        listed
    }
    /// Puts photos' descriptive metadata back, with their rating, flag and
    /// label where the command set them, for undo and redo, without
    /// recording a change of its own; `other` is the command's other side
    /// ([`crate::catalog::Catalog::restore_metadata`]).
    pub fn restore_descriptive(
        &mut self,
        values: &[MetadataSnapshot],
        other: &[MetadataSnapshot],
        ratings: &[Metadata],
    ) -> Result<()> {
        self.restore_descriptive_with_edits(values, other, ratings, &[])
    }
    /// [`Self::restore_descriptive`], also restoring raw edit rows when Read
    /// Metadata from Files replaced photos' develop settings.
    pub(crate) fn restore_descriptive_with_edits(
        &mut self,
        values: &[MetadataSnapshot],
        other: &[MetadataSnapshot],
        ratings: &[Metadata],
        edits: &[EditRowSnapshot],
    ) -> Result<()> {
        // A photo removed since (a virtual copy) is left out.
        let values: Vec<MetadataSnapshot> = values
            .iter()
            .filter(|s| self.photo(s.photo).is_some())
            .cloned()
            .collect();
        // A photo removed since (a virtual copy) is left out of the ratings too.
        let ratings: Vec<Metadata> = ratings
            .iter()
            .filter(|(id, ..)| self.photo(*id).is_some())
            .cloned()
            .collect();
        let edits: Vec<EditRowSnapshot> = edits
            .iter()
            .filter(|e| self.photo(e.photo).is_some())
            .cloned()
            .collect();
        self.session
            .restore_descriptive_with_edits(&values, other, &ratings, &edits)?;
        if !edits.is_empty() {
            self.edits_changed(edits.iter().map(|e| e.photo));
        }
        self.resort_by_capture_time();
        self.filter();
        self.ui_signals.fields_reload = true;
        Ok(())
    }
    /// Lightroom's Read Metadata from Files, for the masters among `ids`:
    /// the files are read in the background, then what they have replaces
    /// the catalog's values, edits included (a location the camera's EXIF
    /// gives only where the catalog has none), as one command.
    pub fn read_metadata_from_files(
        &mut self,
        ids: &[PhotoId],
        libraries: crate::libraries::Libraries,
        defaults: std::sync::Arc<crate::raw_defaults::DevelopDefaults>,
    ) -> Result<()> {
        let converting = Converting {
            libraries,
            defaults,
            assets: self.session.catalog().asset_source(),
        };
        let wanted: std::collections::HashSet<PhotoId> = ids.iter().copied().collect();
        let photos: Vec<(PhotoId, std::path::PathBuf)> = self
            .session
            .photos()
            .iter()
            .filter(|p| wanted.contains(&p.id) && p.master.is_none())
            .map(|p| (p.id, p.path.clone()))
            .collect();
        if photos.is_empty() {
            self.messages
                .warn("Virtual copies are never read from files");
            return Ok(());
        }
        if self.reread.is_some() {
            self.messages
                .warn("Still reading metadata from files; try again when it's done");
            return Ok(());
        }
        let deletions = self.session.catalog().face_data_deletions()?;
        // Each photo's edit now, for its History's step before the file's: one
        // that can't be read has its file's settings worked out when it opens.
        let catalog = self.session.catalog();
        let started: std::collections::HashMap<std::path::PathBuf, Started> = photos
            .iter()
            .filter_map(|(id, path)| {
                let record = catalog.edit_record(*id).ok()?;
                let stamp = catalog.edit_stamp(*id).ok()?;
                let history = catalog.history_data(*id).ok()?;
                Some((
                    path.clone(),
                    Started {
                        id: *id,
                        record,
                        stamp,
                        history,
                    },
                ))
            })
            .collect();
        let workers = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .clamp(1, 8);
        // Pause SidecarWriter immediately (non-blocking) and wait for at most
        // one in-flight sidecar write off the UI thread before reading files.
        self.sidecar_writer.set_paused(true);
        let pause_gate = self.sidecar_writer.pause_gate();
        let wait_result =
            std::sync::Arc::new(std::sync::OnceLock::<Result<(), &'static str>>::new());
        self.reread = Some(Reread {
            paths: photos.iter().cloned().collect(),
            reader: crate::catalog_session::background::Reader::start_parallel(
                photos,
                self.wake(),
                workers,
                move |path| {
                    let waited = wait_result.get_or_init(|| {
                        pause_gate.wait_idle(super::sidecar_writer::PAUSE_WAIT_TIMEOUT)
                    });
                    if let Err(why) = waited {
                        let mut report = crate::catalog::SidecarReport::default();
                        report.unreadable.push((path.to_path_buf(), (*why).into()));
                        return ((None, report), None, None);
                    }
                    let read = crate::catalog_session::reread_file_metadata(path);
                    // The file is opened again only when the camera's counts.
                    let location =
                        crate::catalog_session::camera_location(read.0.as_ref(), &read.1, || {
                            crate::catalog_session::exif_location(path)
                        });
                    let converted = read
                        .0
                        .as_ref()
                        .and_then(|r| r.develop.as_deref())
                        .zip(started.get(path))
                        .map(|(packet, start)| {
                            convert(path, packet, start, &converting).map_err(|e| format!("{e:#}"))
                        });
                    (read, location, converted)
                },
            ),
            read: Vec::new(),
            converted: Default::default(),
            locations: Vec::new(),
            report: Default::default(),
            place: self.place(),
            generation: self.session.generation(),
            deletions,
            done: false,
            shown: 0,
        });
        Ok(())
    }
    /// Stops Read Metadata from Files, dropping what it read, before a
    /// change that may give photos' ids to others.
    pub fn cancel_reread(&mut self) {
        if self.reread.take().is_some() {
            if !self.reads_suspended {
                self.sidecar_writer.set_paused(false);
                if self.session.sidecar_settings().auto_write {
                    self.sidecar_writer.nudge_auto();
                }
            }
            self.messages
                .note("Read Metadata from Files stopped; nothing was read");
            self.reread_finished = Some(Vec::new());
        }
    }
    /// [`Self::poll_reread`], for the app's tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn poll_reread_for_tests(&mut self) {
        self.poll_reread();
    }
    /// [`Self::reread_is_ready`], for the app's tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn reread_is_ready_for_tests(&self) -> bool {
        self.reread_is_ready()
    }
    /// Drains any completed file reads from the background worker without
    /// committing to the catalog yet. Returns whether all files have been read
    /// and are ready to commit.
    pub(crate) fn poll_reread_batch(&mut self) -> bool {
        let Some(reread) = &mut self.reread else {
            return false;
        };
        if !reread.done {
            let (batch, done) = reread.reader.poll();
            for (id, ((read, report), location, converted)) in batch {
                if let Some(location) = location {
                    reread.locations.push((id, location));
                }
                if let Some(converted) = converted {
                    reread.converted.insert(id, converted);
                }
                reread.report.unreadable.extend(report.unreadable);
                reread.report.ignored.extend(report.ignored);
                if let Some(read) = read
                    && let Some(path) = reread.paths.get(&id)
                {
                    reread.read.push((id, path.clone(), read));
                }
            }
            if done {
                reread.done = true;
            }
        }
        reread.done
    }
    /// Whether all files for Read Metadata from Files have been read and are
    /// ready to commit.
    pub(crate) fn reread_is_ready(&self) -> bool {
        self.reread.as_ref().is_some_and(|r| r.done)
    }
    /// Takes a completed Read Metadata from Files batch out of the library so
    /// the caller can flush dirty Develop edits and settle waiting Auto Sync
    /// batches (while [`Self::rereading`] is `false`) before passing it to
    /// [`Self::finish_ready_reread`].
    pub fn take_ready_reread(&mut self) -> Option<Reread> {
        let reread = self.reread.as_mut().filter(|r| r.done)?;
        // The frame that sees the files read draws the status line before it
        // knows, and the next draws it saying so: the one after writes.
        if reread.shown < 2 {
            reread.shown += 1;
            (self.wake)();
            return None;
        }
        self.reread.take()
    }
    /// Commits a ready Read Metadata from Files batch to the catalog (after
    /// any dirty Develop edit, in-flight autosave, and waiting Auto Sync have
    /// been flushed), or aborts it with `abort_reason`.
    pub fn finish_ready_reread(&mut self, reread: Reread, abort_reason: Option<&str>) {
        let edited = if let Some(reason) = abort_reason {
            self.messages.fail(reason);
            Vec::new()
        } else {
            match self.finish_reread(reread) {
                Ok(edited) => edited,
                Err(e) => {
                    self.messages.fail(format!("Metadata not read: {e:#}"));
                    Vec::new()
                }
            }
        };
        if !self.reads_suspended {
            self.sidecar_writer.set_paused(false);
            if self.session.sidecar_settings().auto_write {
                self.sidecar_writer.nudge_auto();
            }
        }
        self.reread_finished = Some(edited);
    }
    /// Takes in what the files read so far had, and once all are read,
    /// writes it as one command.
    pub fn poll_reread(&mut self) {
        if self.poll_reread_batch()
            && let Some(reread) = self.take_ready_reread()
        {
            self.finish_ready_reread(reread, None);
        }
    }
    fn finish_reread(&mut self, reread: Reread) -> Result<Vec<PhotoId>> {
        if reread.generation != self.session.generation() {
            self.messages
                .warn("The catalog changed while its files were read; nothing was read");
            return Ok(Vec::new());
        }
        // Photos removed, or made copies, while their files were read are
        // left out: copies are never read.
        let read: Vec<_> = reread
            .read
            .into_iter()
            .filter(|(id, ..)| self.photo(*id).is_some_and(|p| p.master.is_none()))
            .collect();
        let ids: Vec<PhotoId> = reread
            .paths
            .keys()
            .copied()
            .filter(|id| self.photo(*id).is_some())
            .collect();
        let wanted: std::collections::HashSet<PhotoId> = ids.iter().copied().collect();
        let before = self.session.catalog().metadata_snapshot(&ids)?;
        let ratings_before = self.ratings_by_id(&wanted);
        let all_edits_before = self.session.catalog().edit_row_snapshots(&ids)?;
        // A location the catalog has, or that was removed, stays.
        let locations: Vec<_> = reread
            .locations
            .into_iter()
            .filter(|(id, _)| self.photo(*id).is_some_and(|p| p.master.is_none()))
            .collect();
        let mut report = reread.report;
        let people = self.people_before();
        // Each photo whose file has develop settings gets them as a step of its
        // History, "From Metadata", as Lightroom lists every read, changed or not.
        let mut converted = reread.converted;
        let catalog = self.session.catalog();
        let workers = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .clamp(1, 8);
        // Edits prepared while the files were read are saved as they are while
        // the photo's edit and History are still what they were prepared from.
        let mut ready = Vec::new();
        // Each file's settings not rendered yet, by file.
        let mut not_rendered = Vec::new();
        for (id, path, _) in read.iter().filter(|(.., r)| r.develop.is_some()) {
            let Some(Ok(c)) = converted.get_mut(id) else {
                continue;
            };
            if c.ready.is_some()
                && catalog.edit_stamp(*id).ok() == Some(c.stamp)
                && catalog.history_data(*id).ok().as_ref() == Some(&c.history)
            {
                ready.extend(c.ready.take());
                let c = converted.remove(id);
                if let Some(Ok(c)) = c.filter(|c| c.as_ref().is_ok_and(|c| !c.warnings.is_empty()))
                {
                    not_rendered.push((path.clone(), c.warnings));
                }
            }
        }
        // The others are worked out here.
        let developed: Vec<_> = read
            .iter()
            .filter(|(id, _, r)| r.develop.is_some() && converted.contains_key(id))
            .collect();
        let histories = catalog.load_histories(
            &developed.iter().map(|(id, ..)| *id).collect::<Vec<_>>(),
            workers,
        );
        let mut pending: Vec<_> = developed
            .into_iter()
            .zip(histories)
            .filter_map(|((id, path, r), history)| {
                let packet = r.develop.as_deref()?;
                let c = converted.remove(id)?.ok()?;
                let (before, unread) = if catalog.edit_stamp(*id).ok()? == c.stamp {
                    (c.before.clone(), c.after.is_some())
                } else {
                    let record = catalog.edit_record(*id).ok()?;
                    let before = crate::edits::Start::capture(&record, path, c.defaults.clone())
                        .and_then(|start| start.resolve(&c.metadata, &c.profiles))
                        .ok()?;
                    (before, unread(&record, packet))
                };
                // A History this release can't read is not replaced.
                let saved = history.readable().ok()?;
                // Settings unchanged since the read whose step is still the
                // photo's last are what that read worked out.
                let after = match &c.after {
                    Some(after) => Some(after.clone()),
                    None if !unread => last_read(saved.as_ref()),
                    None => None,
                };
                Some((*id, path, packet, c, before, saved, after))
            })
            .collect();
        // The rest (edited since that read) are worked out now, on several threads.
        let mut rest: Vec<_> = pending.iter_mut().filter(|p| p.6.is_none()).collect();
        if !rest.is_empty() {
            let chunk = rest.len().div_ceil(workers);
            std::thread::scope(|scope| {
                for part in rest.chunks_mut(chunk) {
                    scope.spawn(move || {
                        for (_, _, packet, c, _, _, after) in part.iter_mut().map(|p| &mut **p) {
                            if let Ok(r) = crate::edits::Start::Lightroom((*packet).to_owned())
                                .resolve(&c.metadata, &c.profiles)
                            {
                                c.warnings = r.warnings;
                                *after = Some(r.recipe);
                            }
                        }
                    });
                }
            });
        }
        let steps: Vec<_> = pending
            .into_iter()
            .filter_map(|(id, path, _, c, before, saved, after)| {
                let after = after?;
                if !c.warnings.is_empty() {
                    not_rendered.push((path.clone(), c.warnings));
                }
                let history = with_step(saved, &before.recipe, &after);
                Some((id, path.clone(), c.identity, after, before.export, history))
            })
            .collect();
        let edits: Vec<_> = steps
            .iter()
            .map(
                |(id, path, identity, recipe, export, history)| crate::catalog::EditToSave {
                    id: *id,
                    original: path.into(),
                    source: identity,
                    recipe,
                    export,
                    history: crate::catalog::HistoryUpdate::Replace(history),
                },
            )
            .collect();
        let written = self.session.apply_file_metadata_with_edits(
            &ids,
            &read,
            &locations,
            reread.deletions,
            &edits,
            ready,
        )?;
        report.unreadable.extend(written.unreadable);
        // The files' face regions may have changed the names suggested for faces.
        self.people_names_changed(people);
        let all_edits_after = self.session.catalog().edit_row_snapshots(&ids)?;
        let mut edits_before = Vec::new();
        let mut edits_after = Vec::new();
        let mut edited_ids = Vec::new();
        for (b, a) in all_edits_before.into_iter().zip(all_edits_after) {
            if b != a {
                edited_ids.push(a.photo);
                edits_before.push(b);
                edits_after.push(a);
            }
        }
        if !edited_ids.is_empty() {
            self.edits_changed(edited_ids.iter().copied());
        }
        self.resort_by_capture_time();
        self.filter();
        let after = self.session.catalog().metadata_snapshot(&ids)?;
        let ratings_after = self.ratings_by_id(&wanted);
        let n = ids.len();
        let mut summary = format!("Read metadata from {}", plural(n, "file", "files"));
        let mut problems: Vec<String> = report.summary().into_iter().collect();
        let mut details = report.details();
        if !not_rendered.is_empty() {
            let k = not_rendered.len();
            problems.push(format!(
                "{} settings not rendered yet",
                plural(k, "file has", "files have")
            ));
            for (path, warnings) in &not_rendered {
                for w in warnings {
                    if !details.is_empty() {
                        details.push('\n');
                    }
                    details.push_str(&format!("{}: {w}", path.display()));
                }
            }
        }
        if problems.is_empty() {
            self.messages.done_with_detail(summary.clone(), details);
        } else {
            summary.push_str(" · ");
            summary.push_str(&problems.join(" · "));
            self.messages.warn_with_detail(summary.clone(), details);
        }
        self.ui_signals.fields_reload = true;
        if before != after || ratings_before != ratings_after || !edits_before.is_empty() {
            self.changes.descriptive.push(
                DescriptiveCommand::new(
                    crate::app::shell::undo_log::sequence(),
                    before,
                    after,
                    reread.place.clone(),
                    reread.place,
                    summary,
                )
                .with_ratings(ratings_before, ratings_after)
                .with_edits(edits_before, edits_after),
            );
        }
        Ok(edited_ids)
    }
    /// Rating, flag and label of the photos in `wanted`, by id.
    fn ratings_by_id(&self, wanted: &std::collections::HashSet<PhotoId>) -> Vec<Metadata> {
        let mut found = super::metadata::ratings_of(
            self.session
                .photos()
                .iter()
                .filter(|p| wanted.contains(&p.id)),
        );
        found.sort_by_key(|m| m.0);
        found
    }
    /// The descriptive changes made since the last call, for the undo log.
    pub fn take_descriptive_done(&mut self) -> Vec<DescriptiveCommand> {
        self.changes.take_descriptive()
    }
}
