//! 安装和升级共用的下载缓存。

use super::{Downloader, transfer::display_name};
use crate::config::TEMP_DIR_NAME;
use crate::error::{ManagerError, Result};
use crate::i18n::{TextId, tf};
use crate::platform::{is_fs_dry_run, sha256_file};
use crate::telemetry::report_event;
use crate::ui::{JobOutcome, UiEvent};

use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

const CACHE_DIR_NAME: &str = concat!(".", env!("CARGO_PKG_NAME"), "-cache");
const ASSETS: &str = "assets";
const BEPINEX: &str = "bepinex";

#[derive(Deserialize, Serialize)]
struct CacheRecord {
    sha256: [u8; 32],
    from_primary: Option<bool>,
}

fn cache_dir(dest: &Path, group: &str) -> Option<PathBuf> {
    let temp_dir = dest.parent()?;
    if temp_dir.file_name()? != TEMP_DIR_NAME || is_fs_dry_run() {
        return None;
    }
    Some(temp_dir.parent()?.join(CACHE_DIR_NAME).join(group))
}

fn regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
}

fn read_record(path: &Path) -> Option<CacheRecord> {
    let record = path.with_extension("cache.json");
    if !regular_file(path) || !regular_file(&record) {
        return None;
    }
    let mut bytes = Vec::new();
    File::open(record)
        .ok()?
        .take(1025)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > 1024 {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn scratch_file(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

fn publish(source: &Path, cached: &Path, from_primary: Option<bool>) -> Result<()> {
    if let Some(parent) = cached.parent() {
        fs::create_dir_all(parent)?;
    }
    let archive_tmp = scratch_file(source, ".cache-write.tmp");
    let record_tmp = scratch_file(source, ".cache-record.tmp");
    let mut archive = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&archive_tmp)?;
    let mut record_created = false;

    let result = (|| -> Result<()> {
        let size = io::copy(&mut File::open(source)?, &mut archive)?;
        if size == 0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
        }
        archive.sync_all()?;
        drop(archive);

        let entry = CacheRecord {
            sha256: sha256_file(&archive_tmp)?,
            from_primary,
        };
        let bytes = serde_json::to_vec(&entry)
            .map_err(|error| ManagerError::from(io::Error::other(error)))?;
        let mut record = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&record_tmp)?;
        record_created = true;
        record.write_all(&bytes)?;
        record.sync_all()?;
        drop(record);

        fs::rename(&archive_tmp, cached)?;
        fs::rename(&record_tmp, cached.with_extension("cache.json"))?;
        Ok(())
    })();
    let _ = fs::remove_file(archive_tmp);
    if record_created {
        let _ = fs::remove_file(record_tmp);
    }
    result
}

fn restore_file(cached: &Path, dest: &Path, record: &CacheRecord) -> Result<u64> {
    let mut source = File::open(cached)?;
    let staging = scratch_file(dest, ".cache-read.tmp");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staging)?;

    let copied = io::copy(&mut source, &mut file);
    drop(file);
    let result = (|| -> Result<u64> {
        let size = copied?;
        if size == 0 || sha256_file(&staging)? != record.sha256 {
            return Err(io::Error::from(io::ErrorKind::InvalidData).into());
        }

        fs::rename(&staging, dest)?;
        Ok(size)
    })();
    if result.is_err() {
        let _ = fs::remove_file(staging);
    }
    result
}

impl Downloader<'_> {
    pub(super) fn restore_cached(&self, dest: &Path, slot: usize) -> Result<bool> {
        let Some(cached) =
            cache_dir(dest, ASSETS).and_then(|dir| Some(dir.join(dest.file_name()?)))
        else {
            return Ok(false);
        };
        let Some(record) = read_record(&cached).filter(|record| record.from_primary.is_none())
        else {
            return Ok(false);
        };
        self.restore_cached_file(&cached, dest, &record, slot)
    }

    fn restore_cached_file(
        &self,
        cached: &Path,
        dest: &Path,
        record: &CacheRecord,
        slot: usize,
    ) -> Result<bool> {
        let size = match restore_file(cached, dest, record) {
            Ok(size) => size,
            Err(error) => {
                report_event("Download.Cache.ReadFailed", Some(&error.to_string()));
                return Ok(false);
            }
        };

        let filename = display_name(dest);
        let id = self
            .ui
            .emit(UiEvent::DownloadStart(slot, &filename, Some(size)))?
            .download_id()?;
        self.ui.emit(UiEvent::DownloadUpdate(id, size))?;
        let message = tf(TextId::Log_DownloadCacheHit, &[("name", &filename)]);
        self.ui
            .emit(UiEvent::DownloadFinish(id, &message, JobOutcome::Completed))?;
        report_event("Download.Cache.Hit", Some(&filename));
        Ok(true)
    }

    pub(super) fn cache_download(dest: &Path) {
        if let Some(cached) =
            cache_dir(dest, ASSETS).and_then(|dir| Some(dir.join(dest.file_name()?)))
            && let Err(error) = publish(dest, &cached, None)
        {
            report_event("Download.Cache.WriteFailed", Some(&error.to_string()));
        }
    }

    pub(super) fn restore_cached_bepinex(
        &self,
        dest: &Path,
        build: &str,
        slot: usize,
    ) -> Result<Option<bool>> {
        let Some(dir) = cache_dir(dest, BEPINEX) else {
            return Ok(None);
        };
        let Ok(build) = build.parse::<u64>() else {
            return Ok(None);
        };
        let cached = dir.join(format!("{build}.zip"));
        let Some(record) = read_record(&cached) else {
            return Ok(None);
        };
        let Some(from_primary) = record.from_primary else {
            return Ok(None);
        };
        if !self.restore_cached_file(&cached, dest, &record, slot)? {
            return Ok(None);
        }

        if let Err(error) = update_bepinex_cache(&dir, build, None) {
            report_event("Download.Cache.CleanupFailed", Some(&error.to_string()));
        }
        Ok(Some(from_primary))
    }

    pub(super) fn cache_bepinex(dest: &Path, build: &str, from_primary: bool) {
        if let Some(dir) = cache_dir(dest, BEPINEX)
            && let Ok(build) = build.parse::<u64>()
            && let Err(error) = update_bepinex_cache(&dir, build, Some((dest, from_primary)))
        {
            report_event("Download.Cache.WriteFailed", Some(&error.to_string()));
        }
    }
}

fn update_bepinex_cache(dir: &Path, build: u64, download: Option<(&Path, bool)>) -> Result<()> {
    fs::create_dir_all(dir)?;
    let mut keep = build;
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "zip") || !entry.file_type()?.is_file() {
            continue;
        }
        let Some(other) = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .and_then(|stem| stem.parse::<u64>().ok())
        else {
            continue;
        };
        if path.file_name().and_then(|name| name.to_str()) != Some(&format!("{other}.zip")) {
            continue;
        }
        if other > keep
            && read_record(&path).is_some_and(|record| {
                record.from_primary.is_some()
                    && sha256_file(&path).is_ok_and(|digest| digest == record.sha256)
            })
        {
            keep = other;
        }
        entries.push((other, path));
    }

    let cached = dir.join(format!("{keep}.zip"));
    if keep == build
        && let Some((source, from_primary)) = download
    {
        publish(source, &cached, Some(from_primary))?;
    }
    let _ = fs::remove_file(cached.with_extension("mirror"));
    for (_, old) in entries.into_iter().filter(|(number, _)| *number != keep) {
        fs::remove_file(&old)?;
        let _ = fs::remove_file(old.with_extension("cache.json"));
        let _ = fs::remove_file(old.with_extension("mirror"));
    }
    Ok(())
}
