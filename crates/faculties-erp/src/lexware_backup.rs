//! Read individual files from a Lexware desktop backup. Member identity is the
//! complete archive path, including the company or backup directory.
use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};
use clap::{Args, Subcommand};
use serde_json::json;
use zip06::ZipArchive;

#[derive(Subcommand)]
pub enum Command {
    /// List source categories and database candidates. Include every path with --members.
    Inventory {
        archive: PathBuf,
        #[arg(long)]
        members: bool,
    },
    /// Extract one exact archive member into a new private scratch directory.
    Extract(Extraction),
    /// Extract a selected .db and its same-directory, same-stem .log together.
    Database(Extraction),
}

#[derive(Args)]
pub struct Extraction {
    archive: PathBuf,
    /// Full path as reported by inventory --members.
    member: String,
    /// Parent of the new directory. Defaults to the system temporary directory.
    #[arg(long)]
    scratch: Option<PathBuf>,
    /// Maximum total uncompressed bytes to extract.
    #[arg(long, default_value_t = 8 * 1024 * 1024 * 1024u64)]
    max_bytes: u64,
}

struct Member {
    path: String,
    size: u64,
    compressed_size: u64,
    method: u16,
    crc32: u32,
    encrypted: bool,
    kind: &'static str,
}

struct Backup {
    archive: ZipArchive<BufReader<File>>,
    header_reader: File,
    members: Vec<Member>,
    paths: HashMap<String, usize>,
}

fn u16_at(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap())
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

// Bound ZIP directory allocations before constructing ZipArchive, and retain
// the encryption flags that its raw-reader interface does not expose.
fn directory_flags(file: &mut File) -> Result<Vec<u16>> {
    let len = file.metadata()?.len();
    let tail_start = len.saturating_sub(22 + u64::from(u16::MAX));
    file.seek(SeekFrom::Start(tail_start))?;
    let mut tail = Vec::new();
    file.take(len - tail_start).read_to_end(&mut tail)?;
    ensure!(tail.len() >= 22, "truncated ZIP footer");
    let i = tail[..tail.len() - 18]
        .windows(4)
        .rposition(|b| b == b"PK\x05\x06")
        .context("missing ZIP directory footer")?;
    let end = &tail[i..];
    ensure!(
        end.len() == 22 + usize::from(u16_at(end, 20)),
        "invalid ZIP comment length"
    );
    let footer = tail_start + i as u64;
    ensure!(
        u16_at(end, 4) == 0 && u16_at(end, 6) == 0 && u16_at(end, 8) == u16_at(end, 10),
        "multi-disk ZIP archives are unsupported"
    );
    let mut count = u64::from(u16_at(end, 10));
    let mut size = u64::from(u32_at(end, 12));
    let mut directory_end = footer;
    if footer >= 20 {
        file.seek(SeekFrom::Start(footer - 20))?;
        let mut locator = [0; 20];
        file.read_exact(&mut locator)?;
        if locator.starts_with(b"PK\x06\x07") {
            ensure!(
                u32_at(&locator, 4) == 0 && u32_at(&locator, 16) == 1,
                "multi-disk ZIP64"
            );
            directory_end = u64_at(&locator, 8);
            file.seek(SeekFrom::Start(directory_end))?;
            let mut end64 = [0; 56];
            file.read_exact(&mut end64)?;
            ensure!(
                end64.starts_with(b"PK\x06\x06")
                    && directory_end
                        .checked_add(12)
                        .and_then(|n| n.checked_add(u64_at(&end64, 4)))
                        == Some(footer - 20)
                    && u32_at(&end64, 16) == 0
                    && u32_at(&end64, 20) == 0
                    && u64_at(&end64, 24) == u64_at(&end64, 32),
                "invalid or multi-disk ZIP64 footer"
            );
            count = u64_at(&end64, 32);
            size = u64_at(&end64, 40);
            ensure!(
                u64_at(&end64, 48).checked_add(size) == Some(directory_end),
                "invalid ZIP64 directory bounds"
            );
        }
    }
    ensure!(
        size <= 32 * 1024 * 1024 && count <= 100_000,
        "ZIP directory exceeds the 32 MiB / 100,000 member limit"
    );
    let start = directory_end
        .checked_sub(size)
        .context("invalid ZIP directory size")?;
    file.seek(SeekFrom::Start(start))?;
    let mut directory = vec![0; size as usize];
    file.read_exact(&mut directory)?;
    let mut bytes = &directory[..];
    let mut flags = Vec::with_capacity(count as usize);
    for _ in 0..count {
        ensure!(
            bytes.len() >= 46 && bytes.starts_with(b"PK\x01\x02"),
            "invalid ZIP directory member"
        );
        flags.push(u16_at(bytes, 8));
        let fields = [28, 30, 32].map(|i| usize::from(u16_at(bytes, i)));
        bytes = bytes
            .get(46 + fields.iter().sum::<usize>()..)
            .context("truncated ZIP directory member")?;
    }
    ensure!(bytes.is_empty(), "unexpected bytes in ZIP directory");
    Ok(flags)
}

fn safe_path(name: &str) -> Result<String> {
    let name = name.replace('\\', "/");
    let path = name.strip_suffix('/').unwrap_or(&name);
    ensure!(
        !path.is_empty()
            && !path.chars().any(|c| c.is_control() || c == ':')
            && path.split('/').all(|c| !c.is_empty()
                && c != "."
                && c != ".."
                && !c.ends_with([' ', '.'])
                && !windows_device(c)),
        "unsafe ZIP member path {name:?}"
    );
    Ok(path.to_owned())
}

fn windows_device(component: &str) -> bool {
    let stem = component
        .split('.')
        .next()
        .unwrap_or("")
        .to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "AUX" | "NUL" | "CON" | "PRN" | "CONIN$" | "CONOUT$"
    ) || (stem.starts_with("COM") || stem.starts_with("LPT"))
        && matches!(
            &stem[3..],
            "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
        )
}

fn extension(path: &str) -> &str {
    Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
}

fn sibling(path: &str, ext: &str) -> String {
    Path::new(path)
        .with_extension(ext)
        .to_string_lossy()
        .to_lowercase()
}

impl Backup {
    fn open(path: &Path) -> Result<Self> {
        let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
        ensure!(file.metadata()?.is_file(), "expected a regular backup file");
        let flags = directory_flags(&mut file)?;
        let header_reader = file.try_clone()?;
        let mut archive = ZipArchive::new(BufReader::new(file))?;
        ensure!(
            archive.len() == flags.len(),
            "inconsistent ZIP member count"
        );
        let mut paths = HashMap::new();
        let mut members = Vec::new();
        for (index, flags) in flags.into_iter().enumerate() {
            let entry = archive.by_index_raw(index)?;
            let path = safe_path(entry.name())?;
            ensure!(
                paths.insert(path.to_lowercase(), index).is_none(),
                "duplicate or ambiguous ZIP member path {path:?}"
            );
            let mode = entry.unix_mode().unwrap_or(0) & 0o170000;
            let kind = if entry.is_dir() || mode == 0o040000 {
                "directory"
            } else if mode != 0 && mode != 0o100000 {
                "special"
            } else {
                "file"
            };
            #[allow(deprecated)]
            let method = entry.compression().to_u16();
            members.push(Member {
                path,
                size: entry.size(),
                compressed_size: entry.compressed_size(),
                method,
                crc32: entry.crc32(),
                encrypted: flags & 0x41 != 0,
                kind,
            });
        }
        Ok(Self {
            archive,
            header_reader,
            members,
            paths,
        })
    }

    fn category(&self, m: &Member) -> &'static str {
        if m.kind != "file" {
            return m.kind;
        }
        if m.path.eq_ignore_ascii_case("LXBACKUP/Info.xml") {
            return "backup_metadata";
        }
        match extension(&m.path).to_ascii_lowercase().as_str() {
            "db" => "database_file",
            "log" if self.pair(&m.path, "db").is_some() => "database_log",
            "pdf" => "pdf",
            "xml" => "xml",
            "log" => "log",
            "lsf" | "dot" | "dotx" | "frm" => "form_template",
            _ => "other",
        }
    }

    fn pair(&self, path: &str, ext: &str) -> Option<usize> {
        self.paths
            .get(&sibling(path, ext))
            .copied()
            .filter(|&i| self.members[i].kind == "file")
    }

    fn inventory(&self, all: bool, out: &mut impl Write) -> Result<()> {
        let mut categories = BTreeMap::<&str, u64>::new();
        let mut total = 0u64;
        for m in &self.members {
            let category = self.category(m);
            *categories.entry(category).or_default() += 1;
            total = total
                .checked_add(m.size)
                .context("archive size total overflows")?;
            if all || category == "database_file" {
                let log = if category == "database_file" {
                    self.pair(&m.path, "log").map(|i| &self.members[i].path)
                } else {
                    None
                };
                writeln!(
                    out,
                    "{}",
                    json!({"path":m.path, "category":category, "bytes":m.size,
                    "compressed_bytes":m.compressed_size, "compression_method":m.method,
                    "encrypted":m.encrypted, "paired_log":log})
                )?;
            }
        }
        writeln!(
            out,
            "{}",
            json!({"members":self.members.len(), "uncompressed_bytes":total,"categories":categories})
        )?;
        Ok(())
    }

    fn extract(&mut self, args: Extraction, database: bool) -> Result<()> {
        let path = safe_path(&args.member)?;
        let index = *self
            .paths
            .get(&path.to_lowercase())
            .context("member path absent from backup")?;
        let member = &self.members[index];
        let mut selected = vec![index];
        if database {
            ensure!(
                self.category(member) == "database_file",
                "select a .db member"
            );
            selected.push(
                self.pair(&member.path, "log")
                    .context("no same-directory matching .log; use extract for the .db alone")?,
            );
        }
        let mut total = 0u64;
        for &idx in &selected {
            let m = &self.members[idx];
            ensure!(
                m.kind == "file" && !m.encrypted,
                "member is encrypted or not a regular file: {:?}",
                m.path
            );
            ensure!(
                matches!(m.method, 0 | 8 | 9),
                "unsupported ZIP compression method {} for {:?}",
                m.method,
                m.path
            );
            total = total.checked_add(m.size).context("member sizes overflow")?;
        }
        ensure!(
            total <= args.max_bytes,
            "selected members require {total} bytes, above --max-bytes {}",
            args.max_bytes
        );
        let parent = args
            .scratch
            .unwrap_or_else(std::env::temp_dir)
            .canonicalize()?;
        let mut builder = tempfile::Builder::new();
        builder.prefix("lexware-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let dir = builder.tempdir_in(parent)?;
        let mut outputs = Vec::new();
        for idx in selected {
            let m = &self.members[idx];
            // The raw Deflate64 reader follows offsets from the directory.
            // Check that the local record describes the member we selected.
            let entry = self.archive.by_index_raw(idx)?;
            let resume = self.header_reader.stream_position()?;
            self.header_reader
                .seek(SeekFrom::Start(entry.header_start()))?;
            let mut local = [0; 30];
            self.header_reader.read_exact(&mut local)?;
            ensure!(
                local.starts_with(b"PK\x03\x04")
                    && u16_at(&local, 6) & 0x41 == 0
                    && u16_at(&local, 8) == m.method,
                "local ZIP member method or flags mismatch"
            );
            let mut name = vec![0; usize::from(u16_at(&local, 26))];
            self.header_reader.read_exact(&mut name)?;
            ensure!(
                name == entry.name_raw(),
                "local and central ZIP member names differ"
            );
            self.header_reader.seek(SeekFrom::Start(resume))?;
            drop(entry);
            let dest = dir.path().join(
                Path::new(&m.path)
                    .file_name()
                    .context("missing file name")?,
            );
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut out = options.open(&dest)?;
            let result = if m.method == 9 {
                let mut compressed =
                    BufReader::with_capacity(64 * 1024, self.archive.by_index_raw(idx)?);
                let mut inflater = Box::new(deflate64::InflaterManaged::new());
                copy_checked(
                    |output| loop {
                        let input = compressed.fill_buf()?;
                        let step = inflater.inflate(input, output);
                        ensure!(!step.data_error, "invalid Deflate64 stream");
                        compressed.consume(step.bytes_consumed);
                        if inflater.finished() {
                            ensure!(
                                compressed.fill_buf()?.is_empty(),
                                "trailing compressed bytes"
                            );
                            return Ok(step.bytes_written);
                        }
                        if step.bytes_written != 0 {
                            return Ok(step.bytes_written);
                        }
                        ensure!(step.bytes_consumed != 0, "truncated Deflate64 stream");
                    },
                    &mut out,
                    m,
                )
            } else {
                let mut reader = self.archive.by_index(idx)?;
                copy_checked(|buf| Ok(reader.read(buf)?), &mut out, m)
            };
            result.with_context(|| format!("extract {:?}", m.path))?;
            out.sync_all()?;
            outputs.push(json!({"member":m.path, "path":dest, "bytes":m.size}));
        }
        writeln!(
            io::stdout().lock(),
            "{}",
            json!({"directory":dir.path(), "members":outputs})
        )?;
        let _ = dir.keep();
        Ok(())
    }
}

fn copy_checked(
    mut read: impl FnMut(&mut [u8]) -> Result<usize>,
    out: &mut impl Write,
    m: &Member,
) -> Result<()> {
    let mut buffer = [0; 64 * 1024];
    let mut crc = crc32fast::Hasher::new();
    let mut remaining = m.size;
    loop {
        let n = read(&mut buffer)?;
        if n == 0 {
            break;
        }
        remaining = remaining
            .checked_sub(n as u64)
            .context("output exceeds declared size")?;
        crc.update(&buffer[..n]);
        out.write_all(&buffer[..n])?;
    }
    ensure!(
        remaining == 0 && crc.finalize() == m.crc32,
        "member size or CRC-32 mismatch"
    );
    Ok(())
}

pub fn run(command: Command) -> Result<()> {
    match command {
        Command::Inventory { archive, members } => {
            Backup::open(&archive)?.inventory(members, &mut io::stdout().lock())
        }
        Command::Extract(args) => Backup::open(&args.archive)?.extract(args, false),
        Command::Database(args) => Backup::open(&args.archive)?.extract(args, true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip06::{write::FileOptions, CompressionMethod, ZipWriter};

    fn fixture(dir: &Path, entries: &[(&str, &[u8])]) -> PathBuf {
        let path = dir.join("input.zip");
        let mut zip = ZipWriter::new(File::create(&path).unwrap());
        for &(name, content) in entries {
            zip.start_file(
                name,
                FileOptions::default().compression_method(CompressionMethod::Stored),
            )
            .unwrap();
            zip.write_all(content).unwrap();
        }
        zip.finish().unwrap();
        path
    }

    fn options(archive: &Path, scratch: &Path, member: &str) -> Extraction {
        Extraction {
            archive: archive.to_owned(),
            member: member.to_owned(),
            scratch: Some(scratch.to_owned()),
            max_bytes: 4096,
        }
    }

    #[test]
    fn record_identity_includes_company_and_log_location() {
        let dir = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let archive = fixture(
            dir.path(),
            &[
                ("F1/Company.db", b"first"),
                ("F1/Company.LOG", b"first log"),
                ("F2/Company.db", b"second"),
                ("other/Company.log", b"unrelated"),
                ("F1/misc.xyz", b"opaque"),
            ],
        );
        let mut backup = Backup::open(&archive).unwrap();
        assert_eq!(backup.category(&backup.members[3]), "log");
        assert_eq!(backup.category(&backup.members[4]), "other");
        assert!(backup
            .extract(options(&archive, scratch.path(), "F2/Company.db"), true)
            .is_err());
        backup
            .extract(options(&archive, scratch.path(), "F1/Company.db"), true)
            .unwrap();
        let written = std::fs::read_dir(scratch.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert_eq!(std::fs::read(written.join("Company.db")).unwrap(), b"first");
        assert_eq!(
            std::fs::read(written.join("Company.LOG")).unwrap(),
            b"first log"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(written.metadata().unwrap().permissions().mode() & 0o077, 0);
            assert_eq!(
                written
                    .join("Company.db")
                    .metadata()
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o077,
                0
            );
        }
    }

    #[test]
    fn rejects_ambiguous_names_and_unsafe_paths() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "../bad",
            "nested/../bad",
            "/abs",
            "C:\\bad",
            "\\\\host\\bad",
            "a//b",
            "COM1.log",
        ] {
            assert!(
                Backup::open(&fixture(dir.path(), &[(name, b"")])).is_err(),
                "{name}"
            );
        }
        for duplicate in ["F1/a", "f1/A", "F1\\a"] {
            let path = fixture(dir.path(), &[("F1/a", b"first"), (duplicate, b"second")]);
            assert!(Backup::open(&path).is_err(), "{duplicate}");
        }
    }

    #[test]
    fn corrupt_companion_and_byte_limits_leave_no_partial_files() {
        let dir = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let path = fixture(
            dir.path(),
            &[("A.db", b"database"), ("A.log", b"corrupt this log")],
        );
        let mut capped = options(&path, scratch.path(), "A.db");
        capped.max_bytes = 8;
        assert!(Backup::open(&path).unwrap().extract(capped, true).is_err());
        let mut bytes = std::fs::read(&path).unwrap();
        let pos = bytes
            .windows(16)
            .position(|w| w == b"corrupt this log")
            .unwrap();
        bytes[pos] ^= 0x20;
        std::fs::write(&path, bytes).unwrap();
        assert!(Backup::open(&path)
            .unwrap()
            .extract(options(&path, scratch.path(), "A.db"), true)
            .is_err());
        assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 0);
    }

    #[test]
    fn reads_deflate64_stored_block_and_rejects_an_unfinished_stream() {
        let dir = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let path = fixture(dir.path(), &[("odd.unknown", b"sample")]);
        let mut bytes = std::fs::read(&path).unwrap();
        let data = bytes.windows(6).position(|w| w == b"sample").unwrap();
        bytes.splice(data..data, [1, 6, 0, !6u8, 255]);
        let central = bytes.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
        let footer = bytes.windows(4).position(|w| w == b"PK\x05\x06").unwrap();
        bytes[8..10].copy_from_slice(&9u16.to_le_bytes());
        bytes[18..22].copy_from_slice(&11u32.to_le_bytes());
        bytes[central + 10..central + 12].copy_from_slice(&9u16.to_le_bytes());
        bytes[central + 20..central + 24].copy_from_slice(&11u32.to_le_bytes());
        bytes[footer + 16..footer + 20].copy_from_slice(&(central as u32).to_le_bytes());
        std::fs::write(&path, &bytes).unwrap();
        Backup::open(&path)
            .unwrap()
            .extract(options(&path, scratch.path(), "odd.unknown"), false)
            .unwrap();
        let written = std::fs::read_dir(scratch.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert_eq!(
            std::fs::read(written.join("odd.unknown")).unwrap(),
            b"sample"
        );
        bytes[data] = 0; // missing FINAL block, even though all plaintext and its CRC match
        std::fs::write(&path, bytes).unwrap();
        assert!(Backup::open(&path)
            .unwrap()
            .extract(options(&path, scratch.path(), "odd.unknown"), false)
            .is_err());
        assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 1);
    }

    #[test]
    fn inventories_zip64_and_reports_unknown_compression_without_extracting() {
        let dir = tempfile::tempdir().unwrap();
        let path = fixture(dir.path(), &[("unknown.bin", b"data")]);
        let mut bytes = std::fs::read(&path).unwrap();
        let footer = bytes.len() - 22;
        let central = u32_at(&bytes[footer..], 16) as usize;
        bytes[8..10].copy_from_slice(&123u16.to_le_bytes());
        bytes[central + 10..central + 12].copy_from_slice(&123u16.to_le_bytes());
        let mut extra = vec![0u8; 76];
        extra[..4].copy_from_slice(b"PK\x06\x06");
        extra[4..12].copy_from_slice(&44u64.to_le_bytes());
        extra[12..14].copy_from_slice(&45u16.to_le_bytes());
        extra[14..16].copy_from_slice(&45u16.to_le_bytes());
        extra[24..32].copy_from_slice(&1u64.to_le_bytes());
        extra[32..40].copy_from_slice(&1u64.to_le_bytes());
        extra[40..48].copy_from_slice(&((footer - central) as u64).to_le_bytes());
        extra[48..56].copy_from_slice(&(central as u64).to_le_bytes());
        extra[56..60].copy_from_slice(b"PK\x06\x07");
        extra[64..72].copy_from_slice(&(footer as u64).to_le_bytes());
        extra[72..76].copy_from_slice(&1u32.to_le_bytes());
        bytes.splice(footer..footer, extra);
        std::fs::write(&path, bytes).unwrap();
        let mut backup = Backup::open(&path).unwrap();
        assert_eq!(backup.members[0].method, 123);
        let error = backup
            .extract(options(&path, dir.path(), "unknown.bin"), false)
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("unsupported ZIP compression method 123"));
    }
}
