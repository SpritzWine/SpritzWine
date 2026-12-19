//! Policy and per-job state for the strict v2 print ABI.
//!
//! V2 never uses the legacy in-memory or shared-file token handoff. Each
//! accepted portal choice gets a random identifier and its own private record. A hard
//! link to a fixed claim name is the cross-process, atomic once-only claim.

use crate::print::PrintChoiceV2;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const PORT_PREFIX: &str = "PORTAL:v1:";
const JOB_ID_LEN: usize = 32;
const STATE_DIR_NAME: &str = "spritzwine-print-v2";
const RECORD_SUFFIX: &str = ".job";
const CLAIM_SUFFIX: &str = ".claimed";
const DESTINATION_MAX_BYTES: usize = 4095;
const RECORD_MAX: usize = DESTINATION_MAX_BYTES * 2 + 128;
const TOKEN_LIFETIME_SECS: u64 = 15 * 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Mismatch(&'static str),
    Portal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyError {
    InvalidData,
    DisabledPrintToFile,
    UnexpectedFormat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Ps,
    Pdf,
    Svg,
    Png,
    Jpeg,
    Tiff,
    Unknown,
}

impl Format {
    fn from_declared(token: &str) -> Self {
        match token.to_ascii_lowercase().as_str() {
            "ps" | "postscript" | "application/postscript" | "application/ps" => Self::Ps,
            "pdf" | "application/pdf" => Self::Pdf,
            "svg" | "image/svg+xml" => Self::Svg,
            "png" | "image/png" => Self::Png,
            "jpg" | "jpeg" | "image/jpeg" => Self::Jpeg,
            "tif" | "tiff" | "image/tiff" => Self::Tiff,
            _ => Self::Unknown,
        }
    }

    fn from_extension(path: &str) -> Result<Self, PolicyError> {
        let extension = Path::new(path)
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or("");
        if extension.eq_ignore_ascii_case("postscript") {
            return Err(PolicyError::InvalidData);
        }
        Ok(match extension.to_ascii_lowercase().as_str() {
            "ps" => Self::Ps,
            "pdf" => Self::Pdf,
            "svg" => Self::Svg,
            "png" => Self::Png,
            "jpg" | "jpeg" => Self::Jpeg,
            "tif" | "tiff" => Self::Tiff,
            _ => Self::Unknown,
        })
    }

    fn mime(self) -> &'static str {
        match self {
            Self::Ps => "application/postscript",
            Self::Pdf => "application/pdf",
            Self::Svg => "image/svg+xml",
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Tiff => "image/tiff",
            Self::Unknown => "application/octet-stream",
        }
    }
}

/// Classify a strictly decoded portal choice without changing any state.
pub fn classify(choice: &PrintChoiceV2, print_to_file: bool) -> Result<Route, PolicyError> {
    let output = choice.choice.output_file.as_deref();
    let declared = choice.output_format.as_deref();
    if declared == Some("") {
        return Err(PolicyError::InvalidData);
    }
    if !print_to_file && (output.is_some() || declared.is_some()) {
        return Err(PolicyError::DisabledPrintToFile);
    }

    let Some(path) = output else {
        if declared.is_some() {
            return Err(PolicyError::UnexpectedFormat);
        }
        return Ok(Route::Portal);
    };
    validate_local_path(path)?;

    let extension = Format::from_extension(path)?;
    let declared = declared.map(Format::from_declared);
    match extension {
        Format::Ps => match declared {
            None | Some(Format::Ps) => Ok(Route::Portal),
            Some(format) => Ok(Route::Mismatch(format.mime())),
        },
        // For a non-PS suffix the destination name is authoritative, even if
        // the portal claims a different format.
        format => Ok(Route::Mismatch(format.mime())),
    }
}

fn validate_local_path(path: &str) -> Result<(), PolicyError> {
    if path.is_empty()
        || !path.starts_with('/')
        || path.starts_with("//")
        || path.ends_with('/')
        || path.contains('\0')
        || path.split('/').any(|part| matches!(part, "." | ".."))
        || Path::new(path).file_name().is_none()
    {
        return Err(PolicyError::InvalidData);
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreError;

impl From<std::io::Error> for StoreError {
    fn from(_: std::io::Error) -> Self {
        Self
    }
}

pub fn now_secs() -> Result<u64, StoreError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|_| StoreError)
}

/// Return the canonical lowercase job identifier, or reject the complete port.
pub fn parse_port(port: &str) -> Result<String, StoreError> {
    let id = port.strip_prefix(PORT_PREFIX).ok_or(StoreError)?;
    if !valid_job_id(id) {
        return Err(StoreError);
    }
    Ok(id.to_owned())
}

fn valid_job_id(id: &str) -> bool {
    id.len() == JOB_ID_LEN
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn make_port(id: &str) -> String {
    format!("{PORT_PREFIX}{id}")
}

fn random_job_id() -> Result<String, StoreError> {
    let mut random = [0u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut random)?;
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut id = String::with_capacity(JOB_ID_LEN);
    for byte in random {
        id.push(HEX[(byte >> 4) as usize] as char);
        id.push(HEX[(byte & 0x0f) as usize] as char);
    }
    Ok(id)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimedJob {
    Portal(u32),
    Save(String),
}

#[derive(Debug, Clone)]
enum Record {
    Portal { token: u32, issued: u64 },
    Save { destination: String, issued: u64 },
}

impl Record {
    fn issued(&self) -> u64 {
        match self {
            Self::Portal { issued, .. } | Self::Save { issued, .. } => *issued,
        }
    }

    fn fresh(&self, now: u64) -> bool {
        let issued = self.issued();
        now >= issued && now - issued <= TOKEN_LIFETIME_SECS
    }

    fn into_job(self) -> ClaimedJob {
        match self {
            Self::Portal { token, .. } => ClaimedJob::Portal(token),
            Self::Save { destination, .. } => ClaimedJob::Save(destination),
        }
    }
}

/// Filesystem-backed job state. Constructing this value has no side effects;
/// only arming creates the private directory and only claiming requires it to
/// exist already.
pub struct JobStore {
    runtime: PathBuf,
    root: PathBuf,
}

impl JobStore {
    pub fn from_runtime_dir() -> Result<Self, StoreError> {
        let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").ok_or(StoreError)?);
        if !runtime.is_absolute() {
            return Err(StoreError);
        }
        Ok(Self::at(runtime))
    }

    pub fn at(runtime: PathBuf) -> Self {
        Self {
            root: runtime.join(STATE_DIR_NAME),
            runtime,
        }
    }

    #[cfg(test)]
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn ensure_private(&self, create: bool) -> Result<(), StoreError> {
        if !self.runtime.is_absolute() {
            return Err(StoreError);
        }
        validate_runtime_dir(&self.runtime)?;
        match fs::symlink_metadata(&self.root) {
            Ok(_) => {}
            Err(error) if create && error.kind() == std::io::ErrorKind::NotFound => {
                let mut builder = fs::DirBuilder::new();
                builder.mode(0o700);
                match builder.create(&self.root) {
                    Ok(()) => {
                        fs::set_permissions(&self.root, fs::Permissions::from_mode(0o700))?;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error.into()),
                }
            }
            Err(error) => return Err(error.into()),
        }
        validate_state_dir(&self.root)
    }

    /// Persist one portal token and return its opaque port. No legacy state is
    /// read or written, and a failed write removes the incomplete new record.
    pub fn arm(&self, token: u32, now: u64) -> Result<String, StoreError> {
        if token == 0 {
            return Err(StoreError);
        }
        self.arm_record(now, |id| format!("v1 {id} {token} {now}\n"))
    }

    /// Bind a new local .ps destination to a fresh opaque job identifier. This
    /// record contains no portal token and can never select the Print path.
    pub fn arm_save(&self, destination: &str, now: u64) -> Result<String, StoreError> {
        validate_new_save_destination(destination)?;
        let encoded = hex_encode(destination.as_bytes());
        self.arm_record(now, move |id| format!("s1 {id} {now} {encoded}\n"))
    }

    fn arm_record(
        &self,
        now: u64,
        make_record: impl Fn(&str) -> String,
    ) -> Result<String, StoreError> {
        self.ensure_private(true)?;
        self.cleanup(now)?;

        for _ in 0..8 {
            let id = random_job_id()?;
            let record = make_record(&id);
            if record.len() > RECORD_MAX {
                return Err(StoreError);
            }
            let path = self.root.join(format!("{id}{RECORD_SUFFIX}"));
            let mut options = OpenOptions::new();
            options.write(true).create_new(true).mode(0o600);
            let mut file = match options.open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            };
            let write_result = (|| -> Result<(), StoreError> {
                file.set_permissions(fs::Permissions::from_mode(0o600))?;
                file.write_all(record.as_bytes())?;
                file.sync_all()?;
                Ok(())
            })();
            if let Err(error) = write_result {
                drop(file);
                let _ = fs::remove_file(path);
                return Err(error);
            }
            drop(file);
            return Ok(make_port(&id));
        }
        Err(StoreError)
    }

    /// Atomically claim a job and return its tagged destination variant. The
    /// claim name is fixed per job, so concurrent hard-link attempts have one winner.
    pub fn claim(&self, port: &str, now: u64) -> Result<ClaimedJob, StoreError> {
        let id = parse_port(port)?;
        self.ensure_private(false)?;
        self.cleanup(now)?;
        let record_path = self.root.join(format!("{id}{RECORD_SUFFIX}"));
        let claim_path = self.root.join(format!("{id}{CLAIM_SUFFIX}"));

        // Validate before claiming so malformed, expired, or mismatched records
        // do not get consumed. The second read below validates the claimed inode.
        let record = read_record(&record_path, &id)?;
        if !record.fresh(now) {
            return Err(StoreError);
        }
        fs::hard_link(&record_path, &claim_path)?;
        // A hard link retains the old mtime; refresh it so cleanup cannot
        // mistake a just-claimed job for an abandoned one.
        OpenOptions::new()
            .write(true)
            .open(&claim_path)?
            .set_modified(SystemTime::now())?;
        let claimed = match read_record(&claim_path, &id) {
            Ok(record) if record.fresh(now) => record,
            Ok(_) => return Err(StoreError),
            Err(error) => return Err(error),
        };
        // Once the claim exists, any cleanup failure fails closed. In
        // particular, do not deliver and leave a retryable record behind.
        fs::remove_file(&record_path)?;
        fs::remove_file(&claim_path)?;
        Ok(claimed.into_job())
    }

    fn cleanup(&self, now: u64) -> Result<(), StoreError> {
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let Some((id, claimed)) = state_name(name) else {
                continue;
            };
            let path = entry.path();
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            let mtime_expired = modified_secs(&metadata)
                .map(|modified| now >= modified && now - modified > TOKEN_LIFETIME_SECS)
                .unwrap_or(false);
            let expired = if claimed {
                mtime_expired
            } else {
                match read_record(&path, id) {
                    Ok(record) => !record.fresh(now) || mtime_expired,
                    Err(_) => mtime_expired,
                }
            };
            if expired {
                match fs::remove_file(path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        Ok(())
    }
}

fn state_name(name: &str) -> Option<(&str, bool)> {
    if let Some(id) = name.strip_suffix(RECORD_SUFFIX) {
        return valid_job_id(id).then_some((id, false));
    }
    if let Some(id) = name.strip_suffix(CLAIM_SUFFIX) {
        return valid_job_id(id).then_some((id, true));
    }
    None
}

fn modified_secs(metadata: &Metadata) -> Option<u64> {
    metadata
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_secs())
}

fn validate_runtime_dir(path: &Path) -> Result<(), StoreError> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir()
        || metadata.file_type().is_symlink()
        || metadata.uid() != current_uid()
        || metadata.permissions().mode() & 0o077 != 0
    {
        return Err(StoreError);
    }
    Ok(())
}

fn validate_state_dir(path: &Path) -> Result<(), StoreError> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir()
        || metadata.file_type().is_symlink()
        || metadata.uid() != current_uid()
        || metadata.permissions().mode() & 0o777 != 0o700
    {
        return Err(StoreError);
    }
    Ok(())
}

fn validate_state_file(path: &Path) -> Result<Metadata, StoreError> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file()
        || metadata.file_type().is_symlink()
        || metadata.uid() != current_uid()
        || metadata.permissions().mode() & 0o777 != 0o600
    {
        return Err(StoreError);
    }
    Ok(metadata)
}

fn read_record(path: &Path, expected_id: &str) -> Result<Record, StoreError> {
    validate_state_file(path)?;
    let file = File::open(path)?;
    let mut bytes = Vec::new();
    file.take(RECORD_MAX as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > RECORD_MAX || !bytes.ends_with(b"\n") {
        return Err(StoreError);
    }
    let text = std::str::from_utf8(&bytes[..bytes.len() - 1]).map_err(|_| StoreError)?;
    let fields: Vec<&str> = text.split(' ').collect();
    if fields.len() != 4 || fields[1] != expected_id {
        return Err(StoreError);
    }
    match fields[0] {
        "v1" => {
            let token = parse_decimal::<u32>(fields[2])?;
            let issued = parse_decimal::<u64>(fields[3])?;
            if token == 0 {
                return Err(StoreError);
            }
            Ok(Record::Portal { token, issued })
        }
        "s1" => {
            let issued = parse_decimal::<u64>(fields[2])?;
            let destination = hex_decode(fields[3])?;
            validate_save_path(&destination)?;
            Ok(Record::Save {
                destination,
                issued,
            })
        }
        _ => Err(StoreError),
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    encoded
}

fn hex_decode(encoded: &str) -> Result<String, StoreError> {
    if encoded.is_empty()
        || encoded.len() % 2 != 0
        || !encoded
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(StoreError);
    }
    let mut bytes = Vec::with_capacity(encoded.len() / 2);
    for pair in encoded.as_bytes().chunks_exact(2) {
        let high = (pair[0] as char).to_digit(16).ok_or(StoreError)?;
        let low = (pair[1] as char).to_digit(16).ok_or(StoreError)?;
        bytes.push((high * 16 + low) as u8);
    }
    String::from_utf8(bytes).map_err(|_| StoreError)
}

fn validate_save_path(path: &str) -> Result<(), StoreError> {
    validate_local_path(path).map_err(|_| StoreError)?;
    if path.len() > DESTINATION_MAX_BYTES {
        return Err(StoreError);
    }
    let extension = Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("");
    if !extension.eq_ignore_ascii_case("ps") {
        return Err(StoreError);
    }
    Ok(())
}

pub fn validate_new_save_destination(path: &str) -> Result<(), StoreError> {
    validate_save_path(path)?;
    let parent = Path::new(path).parent().ok_or(StoreError)?;
    let metadata = fs::symlink_metadata(parent)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(StoreError);
    }
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        _ => Err(StoreError),
    }
}

fn parse_decimal<T: std::str::FromStr>(value: &str) -> Result<T, StoreError> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(StoreError);
    }
    value.parse().map_err(|_| StoreError)
}

unsafe extern "C" {
    fn geteuid() -> u32;
}

fn current_uid() -> u32 {
    unsafe { geteuid() }
}

/// Open a regular local spool file, verify its PostScript magic, and rewind it
/// so the portal receives the complete document rather than the magic prefix.
pub fn open_postscript(path: &str) -> Result<File, StoreError> {
    validate_local_path(path).map_err(|_| StoreError)?;
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(StoreError);
    }
    let mut file = File::open(path)?;
    let mut magic = [0u8; 4];
    file.read_exact(&mut magic)?;
    if magic != *b"%!PS" {
        return Err(StoreError);
    }
    file.seek(SeekFrom::Start(0))?;
    Ok(file)
}

/// Publish a complete spooled document at a previously absent .ps destination.
/// The temporary file lives beside the target so hard-link publication is
/// atomic, cannot overwrite an existing destination, and exposes no partial file.
pub fn copy_to_new_destination(source: &File, destination: &str) -> Result<(), StoreError> {
    validate_new_save_destination(destination)?;
    let parent = Path::new(destination).parent().ok_or(StoreError)?;
    let mut attempt = 0;
    let (temporary_path, mut temporary) = loop {
        if attempt == 8 {
            return Err(StoreError);
        }
        attempt += 1;
        let id = random_job_id()?;
        let path = parent.join(format!(".spritzwine-{id}.tmp"));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true).mode(0o600);
        match options.open(&path) {
            Ok(file) => break (path, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    };

    let mut source = source;
    let result = (|| -> Result<(), StoreError> {
        let expected = source.metadata()?.len();
        let copied = std::io::copy(&mut source, &mut temporary)?;
        if copied != expected {
            return Err(StoreError);
        }
        temporary.sync_all()?;
        // Recheck after copying; hard_link below remains the atomic final guard.
        validate_new_save_destination(destination)?;
        fs::hard_link(&temporary_path, Path::new(destination))?;
        Ok(())
    })();
    drop(temporary);

    match result {
        Ok(()) => {
            // The hard link is the commit point; cleanup must not roll it back.
            let _ = remove_temporary_after_publish(&temporary_path);
            Ok(())
        }
        Err(error) => {
            let _ = fs::remove_file(&temporary_path);
            Err(error)
        }
    }
}

#[cfg(test)]
thread_local! {
    static FAIL_POST_PUBLISH_UNLINK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn remove_temporary_after_publish(path: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if FAIL_POST_PUBLISH_UNLINK.with(|fail| fail.get()) {
        return Err(std::io::Error::other(
            "injected post-publication unlink failure",
        ));
    }
    fs::remove_file(path)
}

#[cfg(test)]
pub struct Scratch(PathBuf);

#[cfg(test)]
impl Scratch {
    pub fn new() -> Self {
        let output = std::process::Command::new("mktemp")
            .arg("-d")
            .arg("/tmp/opencode/ps-work.XXXXXXXX")
            .output()
            .unwrap();
        assert!(output.status.success());
        let path = String::from_utf8(output.stdout).unwrap();
        Self(PathBuf::from(path.trim()))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

#[cfg(test)]
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{DeliveryOutcomeV2, PrintBackendV2, PrintOutcomeV2};
    use crate::print::{PrintChoice, PrintRequest};
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Barrier, Mutex};

    fn choice(path: Option<&str>, format: Option<&str>) -> PrintChoiceV2 {
        PrintChoiceV2 {
            choice: PrintChoice {
                token: 7,
                output_file: path.map(str::to_owned),
                ..Default::default()
            },
            output_format: format.map(str::to_owned),
        }
    }

    #[test]
    fn policy_separates_mismatch_from_portal_delivery() {
        assert_eq!(classify(&choice(None, None), true), Ok(Route::Portal));
        assert_eq!(
            classify(&choice(Some("/tmp/a.ps"), None), true),
            Ok(Route::Portal)
        );
        assert_eq!(
            classify(&choice(Some("/tmp/a.ps"), Some("PS")), true),
            Ok(Route::Portal)
        );
        assert_eq!(
            classify(&choice(Some("/tmp/a.ps"), Some("PDF")), true),
            Ok(Route::Mismatch("application/pdf"))
        );
        assert_eq!(
            classify(&choice(Some("/tmp/a.png"), Some("ps")), true),
            Ok(Route::Mismatch("image/png"))
        );
        assert_eq!(
            classify(&choice(Some("/tmp/a.pdf"), Some("svg")), true),
            Ok(Route::Mismatch("application/pdf"))
        );
        assert_eq!(
            classify(&choice(Some("/tmp/a.svg"), None), true),
            Ok(Route::Mismatch("image/svg+xml"))
        );
        assert_eq!(
            classify(&choice(Some("/tmp/a.unknown"), Some("pdf")), true),
            Ok(Route::Mismatch("application/octet-stream"))
        );
        assert_eq!(
            classify(&choice(Some("/tmp/a.ps"), Some("unknown")), true),
            Ok(Route::Mismatch("application/octet-stream"))
        );
        assert_eq!(
            classify(&choice(Some("/tmp/a.jpg"), None), true),
            Ok(Route::Mismatch("image/jpeg"))
        );
        assert_eq!(
            classify(&choice(Some("/tmp/a.jpeg"), Some("ps")), true),
            Ok(Route::Mismatch("image/jpeg"))
        );
        assert_eq!(
            classify(&choice(Some("/tmp/a.tif"), None), true),
            Ok(Route::Mismatch("image/tiff"))
        );
        assert_eq!(
            classify(&choice(Some("/tmp/a.tiff"), Some("pdf")), true),
            Ok(Route::Mismatch("image/tiff"))
        );
        assert_eq!(
            classify(&choice(Some("/tmp/a.ps"), Some("jpg")), true),
            Ok(Route::Mismatch("image/jpeg"))
        );
        assert_eq!(
            classify(&choice(Some("/tmp/a.ps"), Some("image/tiff")), true),
            Ok(Route::Mismatch("image/tiff"))
        );
    }

    #[test]
    fn policy_rejects_ambiguous_or_disabled_choices() {
        assert_eq!(
            classify(&choice(None, Some("ps")), true),
            Err(PolicyError::UnexpectedFormat)
        );
        assert_eq!(
            classify(&choice(Some("/tmp/a.ps"), None), false),
            Err(PolicyError::DisabledPrintToFile)
        );
        assert_eq!(
            classify(&choice(Some("relative/a.ps"), None), true),
            Err(PolicyError::InvalidData)
        );
        assert_eq!(
            classify(&choice(Some("/tmp/a.ps"), Some("")), true),
            Err(PolicyError::InvalidData)
        );
        assert_eq!(
            classify(&choice(Some("/tmp/a.postscript"), None), true),
            Err(PolicyError::InvalidData)
        );
    }

    #[test]
    fn ports_are_strict_and_jobs_are_independent() {
        let scratch = Scratch::new();
        let store = JobStore::at(scratch.path().to_path_buf());
        let first = store.arm(11, 1000).unwrap();
        let second = store.arm(22, 1000).unwrap();
        assert_ne!(first, second);
        assert_eq!(first.len(), PORT_PREFIX.len() + JOB_ID_LEN);
        assert!(parse_port(&first).is_ok());
        assert!(parse_port(first.trim_start_matches(PORT_PREFIX)).is_err());
        assert!(parse_port("PORTAL:v2:00000000000000000000000000000000").is_err());
        assert!(parse_port("PORTAL:v1:0000000000000000000000000000000g").is_err());

        let entries: Vec<_> = fs::read_dir(store.root()).unwrap().collect();
        assert_eq!(entries.len(), 2);
        for entry in entries {
            let metadata = entry.unwrap().metadata().unwrap();
            assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(
            fs::metadata(store.root()).unwrap().permissions().mode() & 0o777,
            0o700
        );

        assert_eq!(store.claim(&first, 1000), Ok(ClaimedJob::Portal(11)));
        assert!(store.claim(&first, 1000).is_err());
        assert_eq!(store.claim(&second, 1000), Ok(ClaimedJob::Portal(22)));
        assert!(store.claim(&second, 1000).is_err());
    }

    #[test]
    fn concurrent_arming_keeps_every_job() {
        let scratch = Scratch::new();
        let store = JobStore::at(scratch.path().to_path_buf());
        let barrier = Barrier::new(17);
        std::thread::scope(|scope| {
            let mut workers = Vec::new();
            for token in 1..=16 {
                let store = &store;
                let barrier = &barrier;
                workers.push(scope.spawn(move || {
                    barrier.wait();
                    store.arm(token, 1000)
                }));
            }
            barrier.wait();
            let ports: Vec<String> = workers
                .into_iter()
                .map(|worker| worker.join().unwrap().unwrap())
                .collect();
            let mut unique = ports.clone();
            unique.sort();
            unique.dedup();
            assert_eq!(unique.len(), 16);
            for (index, port) in ports.iter().enumerate() {
                assert_eq!(
                    store.claim(port, 1000),
                    Ok(ClaimedJob::Portal(index as u32 + 1))
                );
            }
        });
    }

    #[test]
    fn expired_and_mismatched_records_fail_closed() {
        let scratch = Scratch::new();
        let store = JobStore::at(scratch.path().to_path_buf());
        let port = store.arm(99, 1000).unwrap();
        assert!(store.claim(&port, 1000 + TOKEN_LIFETIME_SECS + 1).is_err());

        let other = store.arm(100, 2000).unwrap();
        let id = parse_port(&other).unwrap();
        let record_path = store.root().join(format!("{id}{RECORD_SUFFIX}"));
        fs::write(&record_path, format!("v1 {id} 100 2000\nextra\n")).unwrap();
        fs::set_permissions(&record_path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(store.claim(&other, 2000).is_err());
    }

    #[test]
    fn concurrent_processes_claim_a_job_once() {
        let scratch = Scratch::new();
        let store = JobStore::at(scratch.path().to_path_buf());
        let now = now_secs().unwrap();
        let port = store.arm(1234, now).unwrap();
        let mut children = Vec::new();
        for _ in 0..8 {
            children.push(
                Command::new(std::env::current_exe().unwrap())
                    .arg("--exact")
                    .arg("v2::tests::claim_process_helper")
                    .arg("--nocapture")
                    .arg("--test-threads=1")
                    .env("SP_ROUTE_CLAIM_HELPER", "1")
                    .env("SP_ROUTE_CLAIM_RUNTIME", scratch.path())
                    .env("SP_ROUTE_CLAIM_PORT", &port)
                    .env("SP_ROUTE_CLAIM_NOW", now.to_string())
                    .spawn()
                    .unwrap(),
            );
        }
        let successes = children
            .into_iter()
            .map(|mut child| child.wait().unwrap().success())
            .filter(|success| *success)
            .count();
        assert_eq!(successes, 1);
        assert!(store.claim(&port, now).is_err());
    }

    #[test]
    fn claim_process_helper() {
        if std::env::var_os("SP_ROUTE_CLAIM_HELPER").is_none() {
            return;
        }
        let runtime = std::env::var_os("SP_ROUTE_CLAIM_RUNTIME").unwrap();
        let port = std::env::var("SP_ROUTE_CLAIM_PORT").unwrap();
        let now = std::env::var("SP_ROUTE_CLAIM_NOW")
            .unwrap()
            .parse()
            .unwrap();
        let store = JobStore::at(PathBuf::from(runtime));
        let status = if store.claim(&port, now) == Ok(ClaimedJob::Portal(1234)) {
            0
        } else {
            1
        };
        std::process::exit(status);
    }

    #[test]
    fn postscript_magic_is_checked_and_rewound() {
        let scratch = Scratch::new();
        let path = scratch.path().join("job.ps");
        fs::write(&path, b"%!PS-Adobe-3.0\n%%EOF\n").unwrap();
        let mut file = open_postscript(path.to_str().unwrap()).unwrap();
        let mut contents = String::new();
        file.read_to_string(&mut contents).unwrap();
        assert!(contents.starts_with("%!PS-Adobe-3.0"));

        fs::write(&path, b"%PDF-1.7\n").unwrap();
        assert!(open_postscript(path.to_str().unwrap()).is_err());
    }

    #[test]
    fn cleanup_is_bounded_by_expiry() {
        let scratch = Scratch::new();
        let store = JobStore::at(scratch.path().to_path_buf());
        let old = store.arm(1, 1).unwrap();
        let current = store.arm(2, TOKEN_LIFETIME_SECS + 2).unwrap();
        assert!(store.claim(&old, TOKEN_LIFETIME_SECS + 2).is_err());
        assert_eq!(
            store.claim(&current, TOKEN_LIFETIME_SECS + 2),
            Ok(ClaimedJob::Portal(2))
        );
    }

    struct DeliveryFake {
        outcome: Mutex<Option<DeliveryOutcomeV2>>,
        calls: AtomicUsize,
        tokens: Mutex<Vec<u32>>,
    }

    impl DeliveryFake {
        fn new(outcome: DeliveryOutcomeV2) -> Self {
            Self {
                outcome: Mutex::new(Some(outcome)),
                calls: AtomicUsize::new(0),
                tokens: Mutex::new(Vec::new()),
            }
        }
    }

    impl PrintBackendV2 for DeliveryFake {
        fn prepare_print_v2(&self, _request: &PrintRequest) -> PrintOutcomeV2 {
            PrintOutcomeV2::Unsupported
        }

        fn print_file_v2(&self, file: &File, _title: &str, token: u32) -> DeliveryOutcomeV2 {
            let mut magic = [0u8; 4];
            let mut copy = file;
            copy.read_exact(&mut magic).unwrap();
            assert_eq!(&magic, b"%!PS");
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.tokens.lock().unwrap().push(token);
            self.outcome.lock().unwrap().take().unwrap()
        }
    }

    #[test]
    fn delivery_rejects_bad_input_before_claim_and_replay_after_success() {
        let scratch = Scratch::new();
        let store = JobStore::at(scratch.path().to_path_buf());
        let port = store.arm(42, 1000).unwrap();
        let path = scratch.path().join("job.ps");
        fs::write(&path, b"%PDF-1.7\n").unwrap();
        let path = path.to_str().unwrap();
        let fake = DeliveryFake::new(DeliveryOutcomeV2::Delivered);

        assert_ne!(
            crate::print_v2_with(&fake, path, "title", "42", &store, 1000),
            crate::status::STATUS_SUCCESS
        );
        assert_ne!(
            crate::print_v2_with(&fake, path, "title", &port, &store, 1000),
            crate::status::STATUS_SUCCESS
        );
        assert_eq!(fake.calls.load(Ordering::SeqCst), 0);

        fs::write(path, b"%!PS-Adobe-3.0\n%%EOF\n").unwrap();
        assert_eq!(
            crate::print_v2_with(&fake, path, "title", &port, &store, 1000),
            crate::status::STATUS_SUCCESS
        );
        assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
        assert_eq!(*fake.tokens.lock().unwrap(), vec![42]);

        let replay = DeliveryFake::new(DeliveryOutcomeV2::Delivered);
        assert_ne!(
            crate::print_v2_with(&replay, path, "title", &port, &store, 1000),
            crate::status::STATUS_SUCCESS
        );
        assert_eq!(replay.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn local_save_copies_only_to_its_bound_destination_without_printing() {
        let scratch = Scratch::new();
        let store = JobStore::at(scratch.path().to_path_buf());
        let destination = scratch.path().join("selected.ps");
        let port = store.arm_save(destination.to_str().unwrap(), 1000).unwrap();
        let spool = scratch.path().join("spool.ps");
        let payload = b"%!PS-Adobe-3.0\nlocal save\n";
        fs::write(&spool, payload).unwrap();
        let fake = DeliveryFake::new(DeliveryOutcomeV2::Delivered);

        assert_eq!(
            crate::print_v2_with(&fake, spool.to_str().unwrap(), "title", &port, &store, 1000,),
            crate::status::STATUS_SUCCESS
        );
        assert_eq!(fake.calls.load(Ordering::SeqCst), 0);
        assert!(fake.tokens.lock().unwrap().is_empty());
        assert_eq!(fs::read(&destination).unwrap(), payload.as_slice());
        assert_eq!(fs::read_dir(store.root()).unwrap().count(), 0);

        let replay = DeliveryFake::new(DeliveryOutcomeV2::Delivered);
        assert_ne!(
            crate::print_v2_with(
                &replay,
                spool.to_str().unwrap(),
                "title",
                &port,
                &store,
                1000,
            ),
            crate::status::STATUS_SUCCESS
        );
        assert_eq!(replay.calls.load(Ordering::SeqCst), 0);
        assert_eq!(fs::read(&destination).unwrap(), payload.as_slice());
    }

    #[test]
    fn local_save_never_clobbers_existing_or_special_destinations() {
        let scratch = Scratch::new();
        let store = JobStore::at(scratch.path().to_path_buf());
        let destination = scratch.path().join("raced.ps");
        let port = store.arm_save(destination.to_str().unwrap(), 1000).unwrap();
        fs::write(&destination, b"original").unwrap();
        let spool = scratch.path().join("spool.ps");
        fs::write(&spool, b"%!PS-Adobe-3.0\nnew\n").unwrap();
        let fake = DeliveryFake::new(DeliveryOutcomeV2::Delivered);

        assert_ne!(
            crate::print_v2_with(&fake, spool.to_str().unwrap(), "title", &port, &store, 1000,),
            crate::status::STATUS_SUCCESS
        );
        assert_eq!(fs::read(&destination).unwrap(), b"original");
        assert_eq!(fake.calls.load(Ordering::SeqCst), 0);

        assert!(
            store
                .arm_save(scratch.path().join("output.pdf").to_str().unwrap(), 1000)
                .is_err()
        );
        assert!(
            store
                .arm_save(
                    scratch.path().join("output.postscript").to_str().unwrap(),
                    1000
                )
                .is_err()
        );
        let symlink = scratch.path().join("link.ps");
        std::os::unix::fs::symlink("victim", &symlink).unwrap();
        assert!(store.arm_save(symlink.to_str().unwrap(), 1000).is_err());
    }

    #[test]
    fn local_copy_io_error_leaves_no_partial_target() {
        let scratch = Scratch::new();
        let spool = scratch.path().join("spool.ps");
        fs::write(&spool, b"%!PS-Adobe-3.0\npayload\n").unwrap();
        let source = OpenOptions::new().write(true).open(&spool).unwrap();
        let destination = scratch.path().join("destination.ps");

        assert!(copy_to_new_destination(&source, destination.to_str().unwrap()).is_err());
        assert!(!destination.exists());
        let temporary_files = fs::read_dir(scratch.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".spritzwine-")
            })
            .count();
        assert_eq!(temporary_files, 0);
    }

    #[test]
    fn post_publication_unlink_failure_preserves_delivered_file() {
        let scratch = Scratch::new();
        let spool = scratch.path().join("spool.ps");
        let payload = b"%!PS-Adobe-3.0\npublished\n";
        fs::write(&spool, payload).unwrap();
        let source = File::open(&spool).unwrap();
        let destination = scratch.path().join("destination.ps");

        let result = FAIL_POST_PUBLISH_UNLINK.with(|fail| {
            fail.set(true);
            let result = copy_to_new_destination(&source, destination.to_str().unwrap());
            fail.set(false);
            result
        });

        assert!(result.is_ok());
        assert_eq!(fs::read(&destination).unwrap(), payload.as_slice());
        let temporary = fs::read_dir(scratch.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".spritzwine-")
            })
            .count();
        assert_eq!(temporary, 1);
    }

    #[test]
    fn competing_claims_of_one_local_job_publish_once() {
        let scratch = Scratch::new();
        let store = JobStore::at(scratch.path().to_path_buf());
        let destination = scratch.path().join("selected.ps");
        let port = store.arm_save(destination.to_str().unwrap(), 1000).unwrap();
        let spool = scratch.path().join("spool.ps");
        let payload = b"%!PS-Adobe-3.0\nonce\n";
        fs::write(&spool, payload).unwrap();
        let fake = DeliveryFake::new(DeliveryOutcomeV2::Delivered);
        let barrier = Barrier::new(3);

        let statuses = std::thread::scope(|scope| {
            let mut workers = Vec::new();
            for _ in 0..2 {
                let store = &store;
                let fake = &fake;
                let barrier = &barrier;
                let port = &port;
                let spool = spool.to_str().unwrap();
                workers.push(scope.spawn(move || {
                    barrier.wait();
                    crate::print_v2_with(fake, spool, "title", port, store, 1000)
                }));
            }
            barrier.wait();
            workers
                .into_iter()
                .map(|worker| worker.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(
            statuses
                .iter()
                .filter(|status| **status == crate::status::STATUS_SUCCESS)
                .count(),
            1
        );
        assert_eq!(fake.calls.load(Ordering::SeqCst), 0);
        assert_eq!(fs::read(&destination).unwrap(), payload.as_slice());
    }

    #[test]
    fn competing_local_destinations_have_one_complete_winner() {
        let scratch = Scratch::new();
        let store = JobStore::at(scratch.path().to_path_buf());
        let destination = scratch.path().join("shared.ps");
        let first_port = store.arm_save(destination.to_str().unwrap(), 1000).unwrap();
        let second_port = store.arm_save(destination.to_str().unwrap(), 1000).unwrap();
        let first_spool = scratch.path().join("first.ps");
        let second_spool = scratch.path().join("second.ps");
        let first_payload = b"%!PS-Adobe-3.0\nfirst\n";
        let second_payload = b"%!PS-Adobe-3.0\nsecond payload\n";
        fs::write(&first_spool, first_payload).unwrap();
        fs::write(&second_spool, second_payload).unwrap();
        let fake = DeliveryFake::new(DeliveryOutcomeV2::Delivered);
        let barrier = Barrier::new(3);

        let statuses = std::thread::scope(|scope| {
            let mut workers = Vec::new();
            for (port, spool) in [(&first_port, &first_spool), (&second_port, &second_spool)] {
                let store = &store;
                let fake = &fake;
                let barrier = &barrier;
                workers.push(scope.spawn(move || {
                    barrier.wait();
                    crate::print_v2_with(fake, spool.to_str().unwrap(), "title", port, store, 1000)
                }));
            }
            barrier.wait();
            workers
                .into_iter()
                .map(|worker| worker.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(
            statuses
                .iter()
                .filter(|status| **status == crate::status::STATUS_SUCCESS)
                .count(),
            1
        );
        let contents = fs::read(&destination).unwrap();
        assert!(contents == first_payload.as_slice() || contents == second_payload.as_slice());
        assert_eq!(fake.calls.load(Ordering::SeqCst), 0);
        let temporary_files = fs::read_dir(scratch.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".spritzwine-")
            })
            .count();
        assert_eq!(temporary_files, 0);
    }

    #[test]
    fn delivery_failure_and_no_answer_are_not_retryable() {
        for (outcome, expected) in [
            (
                DeliveryOutcomeV2::Failed,
                crate::status::STATUS_UNSUCCESSFUL,
            ),
            (
                DeliveryOutcomeV2::NoAnswer,
                crate::status::STATUS_IO_DEVICE_ERROR,
            ),
            (
                DeliveryOutcomeV2::Cancelled,
                crate::status::STATUS_CANCELLED,
            ),
        ] {
            let scratch = Scratch::new();
            let store = JobStore::at(scratch.path().to_path_buf());
            let port = store.arm(77, 1000).unwrap();
            let path = scratch.path().join("job.ps");
            fs::write(&path, b"%!PS-Adobe-3.0\n").unwrap();
            let path = path.to_str().unwrap();
            let fake = DeliveryFake::new(outcome);
            assert_eq!(
                crate::print_v2_with(&fake, path, "title", &port, &store, 1000),
                expected
            );
            assert_eq!(fake.calls.load(Ordering::SeqCst), 1);

            let replay = DeliveryFake::new(DeliveryOutcomeV2::Delivered);
            assert_ne!(
                crate::print_v2_with(&replay, path, "title", &port, &store, 1000),
                crate::status::STATUS_SUCCESS
            );
            assert_eq!(replay.calls.load(Ordering::SeqCst), 0);
        }
    }
}
