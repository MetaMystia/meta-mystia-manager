//! ZIP 解压与条目校验。

use crate::error::{ManagerError, Result};
use crate::fs::file_ops::{atomic_rename_or_copy, retry_file_io};
use crate::i18n::{TextId, t, tf};
use crate::platform::is_fs_dry_run;
use crate::telemetry::report_event;

use std::{
    fs, io,
    path::{Component, Path, PathBuf},
};
use zip::ZipArchive;

/// 把 ZIP 条目内容写入目标路径（先写临时文件再原子替换）。
fn write_entry_to_file(entry: &mut impl io::Read, outpath: &Path) -> Result<()> {
    if let Some(parent) = outpath.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            ManagerError::from(io::Error::new(
                e.kind(),
                tf(
                    TextId::Err_CreateDirFailed,
                    &[
                        ("path", &parent.display().to_string()),
                        ("error", &e.to_string()),
                    ],
                ),
            ))
        })?;
    }

    let mut tmp_path = outpath.with_extension("tmp");
    let mut tmp_idx = 0;
    while tmp_path.exists() {
        tmp_idx += 1;
        tmp_path = outpath.with_extension(format!("tmp{tmp_idx}"));
    }

    let mut tmp_file = fs::File::create(&tmp_path).map_err(|e| {
        ManagerError::from(io::Error::new(
            e.kind(),
            tf(
                TextId::Err_CreateTempFileFailed,
                &[
                    ("path", &tmp_path.display().to_string()),
                    ("error", &e.to_string()),
                ],
            ),
        ))
    })?;

    if let Err(e) = io::copy(entry, &mut tmp_file) {
        let _ = fs::remove_file(&tmp_path);
        return Err(ManagerError::from(io::Error::new(
            e.kind(),
            tf(
                TextId::Err_WriteTempFileFailed,
                &[
                    ("path", &tmp_path.display().to_string()),
                    ("error", &e.to_string()),
                ],
            ),
        )));
    }

    drop(tmp_file);
    if let Err(e) = atomic_rename_or_copy(&tmp_path, outpath) {
        let _ = fs::remove_file(&tmp_path);
        return Err(ManagerError::from(io::Error::other(tf(
            TextId::Err_RenameOrCopyFailed,
            &[
                ("path", &tmp_path.display().to_string()),
                ("error", &e.to_string()),
            ],
        ))));
    }

    let _ = fs::remove_file(&tmp_path);

    Ok(())
}

/// ZIP 解压与部署工具。
pub struct Extractor;

impl Extractor {
    /// 列出 ZIP 内会被解压到游戏目录的文件（与解压使用同一套安全校验与排除规则）。
    pub fn list_zip_entries(zip_path: &Path, exclude_patterns: &[&str]) -> Result<Vec<PathBuf>> {
        let file = fs::File::open(zip_path).map_err(|e| {
            ManagerError::from(io::Error::new(
                e.kind(),
                tf(
                    TextId::Err_OpenZipFailed,
                    &[
                        ("path", &zip_path.display().to_string()),
                        ("error", &e.to_string()),
                    ],
                ),
            ))
        })?;
        let mut archive = ZipArchive::new(file).map_err(|e| {
            ManagerError::ExtractFailed(tf(TextId::Err_ReadZipFailed, &[("error", &e.to_string())]))
        })?;
        let mut entries = Vec::new();

        for i in 0..archive.len() {
            let file = archive.by_index(i).map_err(|e| {
                ManagerError::ExtractFailed(tf(
                    TextId::Err_ReadZipEntryFailed,
                    &[("index", &i.to_string()), ("error", &e.to_string())],
                ))
            })?;
            let Some(path) = file.enclosed_name() else {
                continue;
            };

            let name = file.name().map_err(|e| {
                ManagerError::ExtractFailed(tf(
                    TextId::Err_ReadZipEntryFailed,
                    &[("index", &i.to_string()), ("error", &e.to_string())],
                ))
            })?;
            if !Self::is_safe_path(&path) || file.is_symlink() || name.ends_with('/') {
                continue;
            }
            if Self::is_excluded(&path, exclude_patterns) {
                continue;
            }

            entries.push(path);
        }

        Ok(entries)
    }

    /// 安全解压 ZIP 到目录：跳过排除项并防止路径穿越。
    pub fn extract_zip_safe_with_exclusions(
        zip_path: &Path,
        dest_dir: &Path,
        exclude_patterns: &[&str],
    ) -> Result<Vec<PathBuf>> {
        report_event("Extract.Start", Some(&zip_path.display().to_string()));

        let file = match fs::File::open(zip_path) {
            Ok(f) => f,
            Err(e) => {
                return Err(ManagerError::from(io::Error::new(
                    e.kind(),
                    tf(
                        TextId::Err_OpenZipFailed,
                        &[
                            ("path", &zip_path.display().to_string()),
                            ("error", &e.to_string()),
                        ],
                    ),
                )));
            }
        };

        let mut archive = match ZipArchive::new(file) {
            Ok(a) => a,
            Err(e) => {
                report_event(
                    "Extract.Failed.OpenArchive",
                    Some(&format!("{};err={}", zip_path.display(), e)),
                );
                return Err(ManagerError::ExtractFailed(tf(
                    TextId::Err_ReadZipFailed,
                    &[("error", &e.to_string())],
                )));
            }
        };

        let mut extracted_files = Vec::new();

        for i in 0..archive.len() {
            let mut file = archive.by_index(i).map_err(|e| {
                report_event(
                    "Extract.Entry.Failed.ReadEntry",
                    Some(&format!("index:{i};err={e}")),
                );
                ManagerError::ExtractFailed(tf(
                    TextId::Err_ReadZipEntryFailed,
                    &[("index", &i.to_string()), ("error", &e.to_string())],
                ))
            })?;

            let file_path = if let Some(p) = file.enclosed_name() {
                p.clone()
            } else {
                report_event(
                    "Extract.Entry.Failed.UnsafeEnclosedName",
                    Some(&format!("index:{i}")),
                );
                return Err(ManagerError::ExtractFailed(tf(
                    TextId::Err_UnsafeZipPath,
                    &[("path", &format!("index {i}"))],
                )));
            };

            if !Self::is_safe_path(&file_path) {
                report_event(
                    "Extract.Entry.Failed.UnsafePath",
                    Some(&format!("index:{};path={}", i, file_path.display())),
                );
                return Err(ManagerError::ExtractFailed(tf(
                    TextId::Err_UnsafeZipPath,
                    &[("path", &file_path.display().to_string())],
                )));
            }

            if file.is_symlink() {
                report_event(
                    "Extract.Entry.Failed.SymlinkNotAllowed",
                    Some(&format!("index:{};path={}", i, file_path.display())),
                );
                return Err(ManagerError::ExtractFailed(tf(
                    TextId::Err_ZipSymlink,
                    &[("path", &file_path.display().to_string())],
                )));
            }

            if Self::is_excluded(&file_path, exclude_patterns) {
                continue;
            }

            let outpath = dest_dir.join(&file_path);

            let is_directory = file
                .name()
                .map_err(|e| {
                    ManagerError::ExtractFailed(tf(
                        TextId::Err_ReadZipEntryFailed,
                        &[("index", &i.to_string()), ("error", &e.to_string())],
                    ))
                })?
                .ends_with('/');
            if is_directory {
                fs::create_dir_all(&outpath).map_err(|e| {
                    ManagerError::from(io::Error::new(
                        e.kind(),
                        tf(
                            TextId::Err_CreateDirFailed,
                            &[
                                ("path", &outpath.display().to_string()),
                                ("error", &e.to_string()),
                            ],
                        ),
                    ))
                })?;
            } else {
                write_entry_to_file(&mut file, &outpath)?;
                extracted_files.push(outpath);
            }
        }

        report_event(
            "Extract.Success",
            Some(&format!("count:{}", extracted_files.len())),
        );

        Ok(extracted_files)
    }

    /// 解压并部署 BepInEx 包到游戏目录。
    pub fn deploy_bepinex(
        zip_path: &Path,
        game_root: &Path,
        exclude_patterns: &[&str],
    ) -> Result<()> {
        if is_fs_dry_run() {
            eprintln!("[dev] 跳过解压（模拟）：{}", zip_path.display());
            return Ok(());
        }

        report_event(
            "Deploy.BepInEx.Start",
            Some(&zip_path.display().to_string()),
        );

        let res = Self::extract_zip_safe_with_exclusions(zip_path, game_root, exclude_patterns);

        match res {
            Ok(_) => {
                report_event(
                    "Deploy.BepInEx.Success",
                    Some(&zip_path.display().to_string()),
                );
                Ok(())
            }
            Err(e) => {
                report_event(
                    "Deploy.BepInEx.Failed",
                    Some(&format!("path={};err={}", zip_path.display(), e)),
                );
                Err(e)
            }
        }
    }

    /// 把 MetaMystia DLL 部署到插件目录。
    pub fn deploy_metamystia(dll_path: &Path, game_root: &Path) -> Result<()> {
        let plugins_dir = game_root.join("BepInEx/plugins");

        if !plugins_dir.exists() {
            report_event(
                "Deploy.MetaMystia.Failed.NoPluginsDir",
                Some(&plugins_dir.display().to_string()),
            );
            return Err(ManagerError::Other(
                t(TextId::Err_PluginDirMissing).to_string(),
            ));
        }

        let dest = plugins_dir.join(dll_path.file_name().ok_or_else(|| {
            report_event(
                "Deploy.MetaMystia.Failed.InvalidFileName",
                Some(&dll_path.display().to_string()),
            );
            ManagerError::Other(t(TextId::Err_InvalidFileName).to_string())
        })?);

        report_event(
            "Deploy.MetaMystia.Start",
            Some(&dll_path.display().to_string()),
        );

        match Self::copy_to_destination_atomically(dll_path, &dest, "dll.tmp") {
            Ok(()) => {
                report_event(
                    "Deploy.MetaMystia.Success",
                    Some(&dest.display().to_string()),
                );
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// 把 ResourceExample ZIP 部署到资源目录。
    pub fn deploy_resourceex(zip_path: &Path, game_root: &Path) -> Result<()> {
        if is_fs_dry_run() {
            eprintln!("[dev] 跳过文件部署（模拟）：{}", zip_path.display());
            return Ok(());
        }

        let resourceex_dir = game_root.join("ResourceEx");

        if !resourceex_dir.exists() {
            fs::create_dir_all(&resourceex_dir).map_err(|e| {
                ManagerError::from(io::Error::new(
                    e.kind(),
                    tf(
                        TextId::Err_CreateDirFailed,
                        &[
                            ("path", &resourceex_dir.display().to_string()),
                            ("error", &e.to_string()),
                        ],
                    ),
                ))
            })?;
        }

        let filename = zip_path.file_name().ok_or_else(|| {
            ManagerError::Other(tf(
                TextId::Err_InvalidFileName,
                &[("path", &zip_path.display().to_string())],
            ))
        })?;
        let dest = resourceex_dir.join(filename);

        report_event(
            "Deploy.ResourceEx.Start",
            Some(&zip_path.display().to_string()),
        );

        match Self::copy_to_destination_atomically(zip_path, &dest, "zip.tmp") {
            Ok(()) => {
                report_event(
                    "Deploy.ResourceEx.Success",
                    Some(&dest.display().to_string()),
                );
                Ok(())
            }
            Err(e) => Err(e),
        }
    }
    fn is_safe_path(path: &Path) -> bool {
        if path.is_absolute() {
            return false;
        }
        !path.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::Prefix(_) | Component::RootDir
            )
        })
    }

    fn is_excluded(file_path: &Path, exclude_patterns: &[&str]) -> bool {
        exclude_patterns
            .iter()
            .any(|pattern| path_starts_with_ignore_case(file_path, Path::new(pattern)))
    }

    fn copy_to_destination_atomically(src: &Path, dest: &Path, temp_extension: &str) -> Result<()> {
        if is_fs_dry_run() {
            eprintln!("[dev] 跳过文件部署（模拟）：{}", dest.display());
            return Ok(());
        }

        let tmp_dest = dest.with_extension(temp_extension);
        retry_file_io(&[&tmp_dest], || fs::copy(src, &tmp_dest)).map_err(|e| {
            ManagerError::from(io::Error::new(
                e.kind(),
                tf(
                    TextId::Err_CopyFileFailed,
                    &[
                        ("path", &src.display().to_string()),
                        ("error", &e.to_string()),
                    ],
                ),
            ))
        })?;

        if let Err(e) = atomic_rename_or_copy(&tmp_dest, dest) {
            let _ = fs::remove_file(&tmp_dest);

            return Err(ManagerError::from(io::Error::other(tf(
                TextId::Err_InstallFailedName,
                &[
                    ("name", &dest.display().to_string()),
                    ("error", &e.to_string()),
                ],
            ))));
        }

        Ok(())
    }
}

fn path_starts_with_ignore_case(path: &Path, prefix: &Path) -> bool {
    let mut path_components = path.components();

    for prefix_component in prefix.components() {
        let Some(path_component) = path_components.next() else {
            return false;
        };

        if !path_component
            .as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&prefix_component.as_os_str().to_string_lossy())
        {
            return false;
        }
    }

    true
}
