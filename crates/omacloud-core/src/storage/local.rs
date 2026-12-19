//! Local filesystem restic backend (`ReadBackend` + `WriteBackend`) using `std::fs`.

use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

use bytes::Bytes;
use rustic_core::{
    ALL_FILE_TYPES, BytesList, ErrorKind, FileType, Id, ReadBackend, RusticError, RusticResult, WriteBackend,
};

/// Local directory restic repository backend.
#[derive(Clone, Debug)]
pub struct LocalBackend {
    path: PathBuf,
}

impl LocalBackend {
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    fn base_path(&self, tpe: FileType, id: &Id) -> PathBuf {
        let hex_id = id.to_hex();
        match tpe {
            FileType::Config => self.path.clone(),
            FileType::Pack => self.path.join("data").join(&hex_id[0..2]),
            _ => self.path.join(tpe.dirname()),
        }
    }

    fn filename(tpe: FileType, id: &Id) -> String {
        match tpe {
            FileType::Config => "config".to_string(),
            _ => id.to_hex().to_string(),
        }
    }

    fn file_path(&self, tpe: FileType, id: &Id) -> PathBuf {
        self.base_path(tpe, id).join(Self::filename(tpe, id))
    }
}

fn walk_files(dir: &Path, tpe: FileType, out: &mut Vec<(Id, u32)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            walk_files(&entry.path(), tpe, out);
        } else if ft.is_file() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if let Some(id) = Id::parse_some(&name_str, tpe)
                && let Ok(meta) = entry.metadata()
                && let Ok(len) = u32::try_from(meta.len())
            {
                out.push((id, len));
            }
        }
    }
}

impl ReadBackend for LocalBackend {
    fn location(&self) -> String {
        format!("local:{}", self.path.to_string_lossy())
    }

    fn list(&self, tpe: FileType) -> RusticResult<Vec<Id>> {
        if tpe == FileType::Config {
            return Ok(if self.path.join("config").exists() {
                vec![Id::default()]
            } else {
                Vec::new()
            });
        }
        Ok(self.list_with_size(tpe)?.into_iter().map(|(id, _)| id).collect())
    }

    fn list_with_size(&self, tpe: FileType) -> RusticResult<Vec<(Id, u32)>> {
        if tpe == FileType::Config {
            let cfg = self.path.join("config");
            if cfg.exists() {
                let len = cfg
                    .metadata()
                    .ok()
                    .and_then(|m| u32::try_from(m.len()).ok())
                    .unwrap_or_default();
                return Ok(vec![(Id::default(), len)]);
            }
            return Ok(Vec::new());
        }
        let mut found = Vec::new();
        walk_files(&self.path.join(tpe.dirname()), tpe, &mut found);
        Ok(found)
    }

    fn read_full(&self, tpe: FileType, id: &Id) -> RusticResult<Bytes> {
        let filename = self.file_path(tpe, id);
        fs::read(&filename).map(Bytes::from).map_err(|err| {
            RusticError::with_source(ErrorKind::Backend, "Failed to read file `{path}`", err)
                .attach_context("path", filename.to_string_lossy())
        })
    }

    fn read_partial(&self, tpe: FileType, id: &Id, _cacheable: bool, offset: u32, length: u32) -> RusticResult<Bytes> {
        let filename = self.file_path(tpe, id);
        let mut file = File::open(&filename).map_err(|err| {
            RusticError::with_source(ErrorKind::Backend, "Failed to open file `{path}`", err)
                .attach_context("path", filename.to_string_lossy())
        })?;
        _ = file.seek(SeekFrom::Start(u64::from(offset))).map_err(|err| {
            RusticError::with_source(ErrorKind::Backend, "Failed to seek file `{path}`", err)
                .attach_context("path", filename.to_string_lossy())
        })?;
        let mut buf = vec![0u8; length as usize];
        file.read_exact(&mut buf).map_err(|err| {
            RusticError::with_source(ErrorKind::Backend, "Failed to read partial file `{path}`", err)
                .attach_context("path", filename.to_string_lossy())
        })?;
        Ok(Bytes::from(buf))
    }

    fn warmup_path(&self, tpe: FileType, id: &Id) -> String {
        self.file_path(tpe, id).to_string_lossy().into_owned()
    }
}

impl WriteBackend for LocalBackend {
    fn create(&self) -> RusticResult<()> {
        fs::create_dir_all(&self.path).map_err(|err| {
            RusticError::with_source(ErrorKind::InputOutput, "Failed to create directory `{path}`", err)
                .attach_context("path", self.path.display().to_string())
        })?;
        for tpe in ALL_FILE_TYPES {
            let dir = self.path.join(tpe.dirname());
            fs::create_dir_all(&dir).map_err(|err| {
                RusticError::with_source(ErrorKind::InputOutput, "Failed to create directory `{path}`", err)
                    .attach_context("path", dir.display().to_string())
            })?;
        }
        for i in 0u8..=255 {
            let dir = self.path.join("data").join(format!("{i:02x}"));
            fs::create_dir_all(&dir).map_err(|err| {
                RusticError::with_source(ErrorKind::InputOutput, "Failed to create directory `{path}`", err)
                    .attach_context("path", dir.display().to_string())
            })?;
        }
        Ok(())
    }

    fn write_bytes(&self, tpe: FileType, id: &Id, _cacheable: bool, content: BytesList) -> RusticResult<()> {
        let filename = self.file_path(tpe, id);
        let parent = self.base_path(tpe, id);
        fs::create_dir_all(&parent).map_err(|err| {
            RusticError::with_source(ErrorKind::InputOutput, "Failed to create directory `{path}`", err)
                .attach_context("path", parent.display().to_string())
        })?;
        let tmp = parent.join(format!(
            ".{}-tmp-{:016x}",
            Self::filename(tpe, id),
            rand::random::<u64>()
        ));
        let size = u64::try_from(content.size()).expect("size fits u64");
        let mut reader = content.reader();
        let write_res = (|| -> std::io::Result<()> {
            let mut file = fs::OpenOptions::new().create_new(true).write(true).open(&tmp)?;
            file.set_len(size)?;
            _ = std::io::copy(&mut reader, &mut file)?;
            file.sync_all()
        })();
        if let Err(err) = write_res {
            _ = fs::remove_file(&tmp);
            return Err(
                RusticError::with_source(ErrorKind::InputOutput, "Failed to write file `{path}`", err)
                    .attach_context("path", filename.to_string_lossy()),
            );
        }
        fs::rename(&tmp, &filename).map_err(|err| {
            _ = fs::remove_file(&tmp);
            RusticError::with_source(ErrorKind::InputOutput, "Failed to rename `{path}`", err)
                .attach_context("path", filename.to_string_lossy())
        })?;
        Ok(())
    }

    fn remove(&self, tpe: FileType, id: &Id, _cacheable: bool) -> RusticResult<()> {
        let filename = self.file_path(tpe, id);
        fs::remove_file(&filename).map_err(|err| {
            RusticError::with_source(ErrorKind::Backend, "Failed to remove file `{path}`", err)
                .attach_context("path", filename.to_string_lossy())
        })
    }
}
