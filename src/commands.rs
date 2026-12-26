use crate::atomic_output::AtomicOutput;
use crate::error::Result;
use crate::hts::{BamRecord, Header, HtsFile, RecordFilter, BGZF_CACHE_SIZE};
use crate::index::{
    estimated_qbi1_size, estimated_qbi2_size, generate_index_filename, qname_hash64, BamMetadata,
    BucketIndexBuilder, Index, IndexFormat,
};
use std::collections::HashSet;
use std::ffi::CString;
use std::io::{BufWriter, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_INDEX_BACKUP_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GetOrder {
    Query,
    Bam,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OutputFormat {
    Sam,
    Bam,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ColorMode {
    Auto,
    #[cfg(feature = "biosyntax")]
    Always,
    #[cfg(feature = "biosyntax")]
    Never,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CheckMode {
    Quick,
    Full,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StatsFormat {
    Text,
    Json,
}

impl OutputFormat {
    fn hts_mode(self) -> &'static str {
        match self {
            Self::Sam => "w",
            Self::Bam => "wb",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Sam => "SAM",
            Self::Bam => "BAM",
        }
    }
}

struct Hit {
    query_index: usize,
    file_offset: i64,
}

type MissingWriter = BufWriter<std::fs::File>;

struct GetContext<'a> {
    bam: &'a HtsFile,
    header: &'a Header,
    out: &'a mut RecordWriter,
    rec: &'a BamRecord,
    index: &'a Index,
    filter: Option<&'a RecordFilter>,
    missing_out: &'a mut Option<MissingWriter>,
}

impl GetContext<'_> {
    fn record_passes_filter(&self) -> Result<bool> {
        self.filter
            .map(|filter| filter.matches(self.header, self.rec))
            .transpose()
            .map(|result| result.unwrap_or(true))
    }
}

pub(crate) struct GetOptions<'a> {
    pub(crate) input_index: Option<&'a str>,
    pub(crate) threads: usize,
    pub(crate) order: GetOrder,
    pub(crate) no_index: bool,
    pub(crate) unique: bool,
    pub(crate) with_header: bool,
    pub(crate) expr: Option<&'a str>,
    pub(crate) output_format: OutputFormat,
    pub(crate) output_path: Option<&'a str>,
    pub(crate) missing_path: Option<&'a str>,
    pub(crate) readnames_path: Option<&'a str>,
    pub(crate) color_mode: ColorMode,
    pub(crate) command_line: &'a str,
}

pub(crate) struct BuildIndexOptions<'a> {
    pub(crate) output_index: Option<&'a str>,
    pub(crate) verbose: bool,
    pub(crate) threads: usize,
    pub(crate) memory_limit: usize,
    pub(crate) bucket_bits: u8,
    pub(crate) sort_threads: usize,
    pub(crate) temp_dir: Option<&'a str>,
    pub(crate) index_format: IndexFormat,
    pub(crate) qbi2_radix_bits: Option<u8>,
}

pub(crate) fn build_index(input_bam: &str, options: BuildIndexOptions<'_>) -> Result<()> {
    let out_fn = generate_index_filename(Some(input_bam), options.output_index)?;
    if paths_refer_to_same_file(Path::new(&out_fn), Path::new(input_bam)) {
        return Err(format!(
            "[qbix] output index must not overwrite the input BAM: {out_fn}"
        ));
    }
    let resolved_out_fn = AtomicOutput::resolve_destination(&out_fn)?;
    let resolved_out_fn = resolved_out_fn
        .to_str()
        .ok_or_else(|| "[qbix] output index target is not valid UTF-8".to_string())?;
    let bam =
        HtsFile::open(input_bam, "r").map_err(|_| format!("[qbix] could not open {input_bam}"))?;
    bam.set_threads(options.threads)?;
    let header = bam
        .read_header()
        .map_err(|_| format!("[qbix] could not read BAM header from {input_bam}"))?;
    let bam_metadata = BamMetadata::from_bam(input_bam, header.text_hash()?)?;
    let rec = BamRecord::new()?;
    let mut builder = BucketIndexBuilder::new_with_format_and_radix(
        resolved_out_fn,
        options.memory_limit,
        options.bucket_bits,
        options.sort_threads,
        options.temp_dir,
        options.index_format,
        options.qbi2_radix_bits,
    )?;
    let mut file_offset = bam
        .tell()
        .map_err(|_| format!("[qbix] {input_bam} is not a BGZF-compressed BAM file"))?;

    loop {
        let ret = bam.read_next(&header, &rec);
        if ret < -1 {
            return Err(format!(
                "[qbix] error while reading BAM records from {input_bam}"
            ));
        }
        if ret < 0 {
            break;
        }

        let readname = rec.qname()?;
        let record = builder.add(readname, file_offset)?;
        if options.verbose
            && (builder.total_records() == 1 || builder.total_records().is_multiple_of(100_000))
        {
            eprintln!(
                "[qbix] build: record {} [{} {}] {}",
                builder.total_records(),
                record.qhash,
                record.file_offset,
                readname
            );
        }
        file_offset = bam.tell()?;
    }

    if options.verbose {
        eprintln!("[qbix] build: writing to disk...");
    }
    let total_records = builder.total_records();
    builder.finish(bam_metadata)?;
    if options.verbose {
        eprintln!("[qbix] build: wrote index for {total_records} records.");
    }
    Ok(())
}

pub(crate) fn get_records<I>(input_bam: &str, readnames: I, options: GetOptions<'_>) -> Result<()>
where
    I: IntoIterator<Item = Result<String>>,
{
    let input_index = generate_index_filename(Some(input_bam), options.input_index)?;
    let output_path = options.output_path.unwrap_or("-");
    validate_get_paths(
        input_bam,
        &input_index,
        output_path,
        options.missing_path,
        options.readnames_path,
    )?;
    let atomic_output = (output_path != "-")
        .then(|| AtomicOutput::new(output_path))
        .transpose()?;
    let bam_sidecars = if options.output_format == OutputFormat::Bam {
        atomic_output
            .as_ref()
            .map(|output| bam_sidecar_paths(output_path, output.destination()))
            .transpose()?
    } else {
        None
    };
    if let Some(sidecars) = &bam_sidecars {
        validate_bam_sidecar_paths(
            sidecars,
            input_bam,
            &input_index,
            output_path,
            options.missing_path,
            options.readnames_path,
        )?;
    }

    let bam = HtsFile::open(input_bam, "r")
        .map_err(|_| format!("[qbix] could not open BAM file: {input_bam}"))?;
    bam.set_threads(options.threads)?;
    bam.set_bgzf_cache_size(BGZF_CACHE_SIZE)?;
    let header = bam
        .read_header()
        .map_err(|_| format!("[qbix] could not read BAM header: {input_bam}"))?;
    let bam_metadata = BamMetadata::from_bam(input_bam, header.text_hash()?)?;
    let index = Index::load(Some(input_bam), Some(&input_index), Some(bam_metadata))?;
    let filter = options.expr.map(RecordFilter::new).transpose()?;
    let output_header = header.duplicate()?;
    if options.order == GetOrder::Query {
        output_header.set_unknown_sort_order()?;
    }
    output_header.add_qbix_program(options.command_line)?;
    let index_extension = if bam_sidecars.is_some()
        && options.order == GetOrder::Bam
        && !options.no_index
        && header.is_coordinate_sorted()?
    {
        Some(if header.needs_csi()? { "csi" } else { "bai" })
    } else {
        None
    };
    let index_atomic = index_extension
        .map(|extension| AtomicOutput::new_no_follow(&format!("{output_path}.{extension}")))
        .transpose()?;
    let write_path = atomic_output
        .as_ref()
        .map(AtomicOutput::path)
        .transpose()?
        .unwrap_or(output_path);
    let missing_atomic = options.missing_path.map(AtomicOutput::new).transpose()?;
    let mut missing_out = missing_atomic
        .as_ref()
        .map(|output| {
            let path = output.path()?;
            std::fs::File::create(path)
                .map(BufWriter::new)
                .map_err(|e| format!("[qbix] could not open missing QNAME output {path}: {e}"))
        })
        .transpose()?;
    let rec = BamRecord::new()?;
    let mut out = RecordWriter::open(
        write_path,
        options.output_format,
        options.color_mode,
        options.with_header,
        options.threads,
        &output_header,
        index_atomic
            .as_ref()
            .map(AtomicOutput::path)
            .transpose()?
            .map(|path| (path, index_extension == Some("csi"))),
    )?;

    {
        let mut context = GetContext {
            bam: &bam,
            header: &output_header,
            out: &mut out,
            rec: &rec,
            index: &index,
            filter: filter.as_ref(),
            missing_out: &mut missing_out,
        };
        if options.order == GetOrder::Query {
            // Query order can seek and emit each QNAME immediately. Do not
            // collect this iterator: it may be a large or unbounded stdin
            // stream, and processing must begin before the producer reaches EOF.
            write_hits_in_query_order(&mut context, readnames, options.unique)?;
        } else {
            // BAM order cannot emit incrementally because all candidate offsets
            // must be known before sorting. This intentionally consumes stdin
            // to EOF and retains the QNAMEs; --unique is applied while collecting.
            let readnames = collect_readnames(readnames, options.unique)?;
            write_hits_in_bam_order(&mut context, &readnames)?;
        }
    }

    out.finish()?;
    flush_missing_qnames(&mut missing_out)?;
    drop(missing_out);
    if let Some(missing_atomic) = missing_atomic {
        missing_atomic.commit()?;
    }
    let mut old_indexes = bam_sidecars
        .as_ref()
        .map(|paths| OldIndexBackups::stage(paths))
        .transpose()?;
    if let Some(atomic_output) = atomic_output {
        if let Err(error) = atomic_output.commit() {
            return match old_indexes.as_mut().map(OldIndexBackups::restore) {
                Some(Err(restore_error)) => Err(format!("{error}; {restore_error}")),
                _ => Err(error),
            };
        }
    }
    if let Some(old_indexes) = &mut old_indexes {
        old_indexes.bam_published();
    }
    let index_result = index_atomic.map(AtomicOutput::commit).unwrap_or(Ok(()));
    let cleanup_result = old_indexes.map(OldIndexBackups::discard).unwrap_or(Ok(()));
    match (index_result, cleanup_result) {
        (Err(index_error), Err(cleanup_error)) => Err(format!("{index_error}; {cleanup_error}")),
        (Err(error), _) | (_, Err(error)) => Err(error),
        (Ok(()), Ok(())) => Ok(()),
    }
}

/// Move old coordinate indexes out of the paths readers discover before
/// publishing a replacement BAM. If publication fails, restore the old pair.
struct OldIndexBackups {
    directories: Vec<PathBuf>,
    moved: Vec<(PathBuf, PathBuf)>,
    restore_on_drop: bool,
}

impl OldIndexBackups {
    fn stage(sidecars: &[String]) -> Result<Self> {
        let mut old = Vec::new();
        for sidecar in sidecars {
            match std::fs::symlink_metadata(sidecar) {
                Ok(metadata)
                    if metadata.file_type().is_file() || metadata.file_type().is_symlink() =>
                {
                    old.push(PathBuf::from(sidecar));
                }
                Ok(_) => {
                    return Err(format!(
                        "[qbix] output index is not a regular file or symlink: {sidecar}"
                    ))
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!(
                        "[qbix] could not inspect output index {sidecar}: {error}"
                    ));
                }
            }
        }
        let mut backups = Self {
            directories: Vec::new(),
            moved: Vec::new(),
            restore_on_drop: true,
        };
        for original in old {
            let parent = original.parent().unwrap_or_else(|| Path::new("."));
            let directory = match backups
                .directories
                .iter()
                .find(|directory| directory.parent() == Some(parent))
            {
                Some(directory) => directory.clone(),
                None => {
                    let directory = reserve_index_backup_directory(&original)?;
                    backups.directories.push(directory.clone());
                    directory
                }
            };
            let backup = directory.join(original.file_name().unwrap());
            std::fs::rename(&original, &backup).map_err(|error| {
                format!(
                    "[qbix] could not back up output index {}: {error}",
                    original.display()
                )
            })?;
            backups.moved.push((original, backup));
        }
        Ok(backups)
    }

    fn restore(&mut self) -> Result<()> {
        while let Some((original, backup)) = self.moved.pop() {
            if let Err(error) = std::fs::rename(&backup, &original) {
                self.moved.push((original.clone(), backup));
                return Err(format!(
                    "[qbix] could not restore output index {}: {error}",
                    original.display()
                ));
            }
        }
        self.remove_directories()?;
        self.restore_on_drop = false;
        Ok(())
    }

    fn bam_published(&mut self) {
        self.restore_on_drop = false;
    }

    fn discard(mut self) -> Result<()> {
        for (_, backup) in self.moved.drain(..) {
            std::fs::remove_file(&backup).map_err(|error| {
                format!(
                    "[qbix] could not remove old output index {}: {error}",
                    backup.display()
                )
            })?;
        }
        self.remove_directories()
    }

    fn remove_directories(&mut self) -> Result<()> {
        while let Some(directory) = self.directories.pop() {
            if let Err(error) = std::fs::remove_dir(&directory) {
                self.directories.push(directory.clone());
                return Err(format!(
                    "[qbix] could not remove index backup directory {}: {error}",
                    directory.display()
                ));
            }
        }
        Ok(())
    }
}

fn reserve_index_backup_directory(original: &Path) -> Result<PathBuf> {
    let parent = original.parent().unwrap_or_else(|| Path::new("."));
    let name = original
        .file_name()
        .ok_or_else(|| format!("[qbix] invalid output index path: {}", original.display()))?;
    for _ in 0..1000 {
        let mut backup_name = name.to_os_string();
        backup_name.push(format!(
            ".qbix-backup-{}-{}",
            std::process::id(),
            NEXT_INDEX_BACKUP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let candidate = parent.join(backup_name);
        match std::fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!(
                    "[qbix] could not reserve backup for output indexes: {error}"
                ));
            }
        }
    }
    Err("[qbix] could not reserve backup for output indexes".to_string())
}

impl Drop for OldIndexBackups {
    fn drop(&mut self) {
        if self.restore_on_drop {
            let _ = self.restore();
        }
    }
}

fn validate_bam_sidecar_paths(
    sidecars: &[String],
    input_bam: &str,
    input_index: &str,
    output_path: &str,
    missing_path: Option<&str>,
    readnames_path: Option<&str>,
) -> Result<()> {
    for sidecar in sidecars {
        match std::fs::symlink_metadata(sidecar) {
            Ok(metadata)
                if !metadata.file_type().is_file() && !metadata.file_type().is_symlink() =>
            {
                return Err(format!(
                    "[qbix] output index is not a regular file or symlink: {sidecar}"
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "[qbix] could not inspect output index {sidecar}: {error}"
                ));
            }
        }
        for (label, protected) in [
            ("input BAM", Some(input_bam)),
            ("input index", Some(input_index)),
            ("output BAM", Some(output_path)),
            ("missing QNAME output", missing_path),
            ("read-name input", readnames_path),
        ] {
            if protected
                .is_some_and(|path| paths_refer_to_same_file(Path::new(sidecar), Path::new(path)))
            {
                return Err(format!(
                    "[qbix] output index must not overwrite the {label}: {sidecar}"
                ));
            }
        }
    }
    Ok(())
}

fn bam_sidecar_paths(requested: &str, destination: &Path) -> Result<Vec<String>> {
    let mut bam_paths = Vec::new();
    let mut current = PathBuf::from(requested);
    let mut resolved_chain = false;
    for _ in 0..64 {
        bam_paths.push(current.clone());
        let metadata = match std::fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                resolved_chain = true;
                break;
            }
            Err(error) => {
                return Err(format!(
                    "[qbix] could not inspect output BAM symlink {}: {error}",
                    current.display()
                ));
            }
        };
        if !metadata.file_type().is_symlink() {
            resolved_chain = true;
            break;
        }
        let target = std::fs::read_link(&current).map_err(|error| {
            format!(
                "[qbix] could not read output BAM symlink {}: {error}",
                current.display()
            )
        })?;
        current = if target.is_absolute() {
            target
        } else {
            current
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(target)
        };
    }
    if !resolved_chain {
        return Err("[qbix] output BAM has too many symlink hops".to_string());
    }
    bam_paths.push(destination.to_path_buf());

    let mut seen = HashSet::new();
    let mut paths = Vec::new();
    for bam_path in bam_paths {
        let parent = bam_path.parent().unwrap_or_else(|| Path::new("."));
        let parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        let canonical_parent = std::fs::canonicalize(parent).map_err(|error| {
            format!(
                "[qbix] could not resolve output BAM directory {}: {error}",
                parent.display()
            )
        })?;
        let file_name = Path::new(
            bam_path
                .file_name()
                .ok_or_else(|| "[qbix] invalid output BAM path".to_string())?,
        );
        // HTSlib discovers indexes with either an appended or a replaced extension.
        for extension in ["bai", "csi"] {
            let mut appended = file_name.as_os_str().to_os_string();
            appended.push(".");
            appended.push(extension);
            for name in [PathBuf::from(appended), file_name.with_extension(extension)] {
                if name == file_name || !seen.insert(canonical_parent.join(&name)) {
                    continue;
                }
                let path = bam_path
                    .with_file_name(name)
                    .into_os_string()
                    .into_string()
                    .map_err(|_| "[qbix] output index path is not valid UTF-8".to_string())?;
                paths.push(path);
            }
        }
    }
    Ok(paths)
}

fn validate_get_paths(
    input_bam: &str,
    input_index: &str,
    output_path: &str,
    missing_path: Option<&str>,
    readnames_path: Option<&str>,
) -> Result<()> {
    if missing_path == Some("-") {
        return Err("[qbix] --missing requires a file path; '-' is not supported".to_string());
    }

    for (option, path) in [("--output", Some(output_path)), ("--missing", missing_path)] {
        let Some(path) = path.filter(|path| *path != "-") else {
            continue;
        };
        for (input, input_path) in [
            ("input BAM", Some(input_bam)),
            ("input index", Some(input_index)),
            ("read-name input", readnames_path),
        ] {
            let Some(input_path) = input_path else {
                continue;
            };
            if paths_refer_to_same_file(Path::new(path), Path::new(input_path)) {
                return Err(format!(
                    "[qbix] {option} path must not overwrite the {input}: {path}"
                ));
            }
        }
    }

    if let Some(missing_path) = missing_path {
        if paths_refer_to_same_file(Path::new(output_path), Path::new(missing_path)) {
            return Err("[qbix] --missing and --output must use different paths".to_string());
        }
    }
    Ok(())
}

pub(crate) fn paths_refer_to_same_file(first: &Path, second: &Path) -> bool {
    same_existing_file(first, second) || comparable_path(first) == comparable_path(second)
}

#[cfg(unix)]
fn same_existing_file(first: &Path, second: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;

    match (std::fs::metadata(first), std::fs::metadata(second)) {
        (Ok(first), Ok(second)) => first.dev() == second.dev() && first.ino() == second.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_existing_file(first: &Path, second: &Path) -> bool {
    match (std::fs::canonicalize(first), std::fs::canonicalize(second)) {
        (Ok(first), Ok(second)) => first == second,
        _ => false,
    }
}

fn comparable_path(path: &Path) -> PathBuf {
    if let Ok(path) = std::fs::canonicalize(path) {
        return path;
    }
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    match (absolute.parent(), absolute.file_name()) {
        (Some(parent), Some(file_name)) => std::fs::canonicalize(parent)
            .map(|parent| parent.join(file_name))
            .unwrap_or(absolute),
        _ => absolute,
    }
}

fn write_hits_in_query_order<I>(
    context: &mut GetContext<'_>,
    readnames: I,
    unique: bool,
) -> Result<()>
where
    I: IntoIterator<Item = Result<String>>,
{
    let mut seen = HashSet::new();
    let mut query_count = 0usize;
    for readname in readnames {
        let readname = readname?;
        query_count += 1;
        if unique && !seen.insert(readname.clone()) {
            continue;
        }
        let mut found = false;
        for file_offset in context.index.candidate_offsets(&readname)? {
            let file_offset = file_offset?;
            context
                .bam
                .read_record_at(context.header, context.rec, file_offset)?;
            if context.rec.qname()? == readname.as_str() {
                found = true;
                if context.record_passes_filter()? {
                    context.out.write_record(context.header, context.rec)?;
                }
            }
        }
        if !found {
            write_missing_qname(context.missing_out, &readname)?;
        }
    }
    if query_count == 0 {
        return Err("[qbix] missing required argument: readnames".to_string());
    }
    Ok(())
}

fn collect_readnames<I>(readnames: I, unique: bool) -> Result<Vec<String>>
where
    I: IntoIterator<Item = Result<String>>,
{
    let mut collected = Vec::new();
    let mut seen = HashSet::new();
    for readname in readnames {
        let readname = readname?;
        if !unique || seen.insert(readname.clone()) {
            collected.push(readname);
        }
    }
    if collected.is_empty() {
        return Err("[qbix] missing required argument: readnames".to_string());
    }
    Ok(collected)
}

fn write_hits_in_bam_order(context: &mut GetContext<'_>, readnames: &[String]) -> Result<()> {
    let mut hits = Vec::new();
    for (query_index, readname) in readnames.iter().enumerate() {
        for file_offset in context.index.candidate_offsets(readname)? {
            hits.push(Hit {
                query_index,
                file_offset: file_offset?,
            });
        }
    }
    hits.sort_by_key(|hit| hit.file_offset);

    let mut found = context
        .missing_out
        .is_some()
        .then(|| vec![false; readnames.len()]);
    for hit in hits {
        context
            .bam
            .read_record_at(context.header, context.rec, hit.file_offset)?;
        if context.rec.qname()? == readnames[hit.query_index].as_str() {
            if let Some(found) = &mut found {
                found[hit.query_index] = true;
            }
            if context.record_passes_filter()? {
                context.out.write_record(context.header, context.rec)?;
            }
        }
    }
    if let Some(found) = found {
        for (readname, found) in readnames.iter().zip(found) {
            if !found {
                write_missing_qname(context.missing_out, readname)?;
            }
        }
    }
    Ok(())
}

fn write_missing_qname(missing_out: &mut Option<MissingWriter>, readname: &str) -> Result<()> {
    let Some(out) = missing_out else {
        return Ok(());
    };
    writeln!(out, "{readname}")
        .map_err(|e| format!("[qbix] could not write missing QNAME output: {e}"))
}

fn flush_missing_qnames(missing_out: &mut Option<MissingWriter>) -> Result<()> {
    let Some(out) = missing_out else {
        return Ok(());
    };
    out.flush()
        .map_err(|e| format!("[qbix] could not write missing QNAME output: {e}"))
}

enum RecordWriter {
    Hts {
        file: HtsFile,
        index_path: Option<CString>,
    },
    #[cfg(feature = "biosyntax")]
    Colored(ColorSamWriter),
}

impl RecordWriter {
    fn open(
        output_path: &str,
        output_format: OutputFormat,
        color_mode: ColorMode,
        with_header: bool,
        threads: usize,
        header: &Header,
        index_output: Option<(&str, bool)>,
    ) -> Result<Self> {
        if should_color(output_format, color_mode, output_path) {
            #[cfg(feature = "biosyntax")]
            {
                return Ok(Self::Colored(ColorSamWriter::open(
                    output_path,
                    with_header.then_some(header),
                )?));
            }
            #[cfg(not(feature = "biosyntax"))]
            {
                return Err(
                    "[qbix] colored SAM output requires building with --features biosyntax"
                        .to_string(),
                );
            }
        }

        let out = HtsFile::open(output_path, output_format.hts_mode()).map_err(|_| {
            format!(
                "[qbix] could not open {} output: {output_path}",
                output_format.name()
            )
        })?;
        if output_format == OutputFormat::Bam {
            out.set_threads(threads)?;
        }
        if output_format == OutputFormat::Bam || with_header {
            out.write_header(header)?;
        }
        let index_path = index_output
            .map(|(path, csi)| {
                CString::new(path)
                    .map(|path| (path, csi))
                    .map_err(|_| "[qbix] index path contains NUL".to_string())
            })
            .transpose()?;
        if let Some((path, csi)) = &index_path {
            out.start_index(header, path, *csi)?;
        }
        Ok(Self::Hts {
            file: out,
            index_path: index_path.map(|(path, _)| path),
        })
    }

    fn write_record(&mut self, header: &Header, rec: &BamRecord) -> Result<()> {
        match self {
            Self::Hts { file, .. } => file.write_record(header, rec),
            #[cfg(feature = "biosyntax")]
            Self::Colored(out) => out.write_record(header, rec),
        }
    }

    fn finish(self) -> Result<()> {
        match self {
            Self::Hts { file, index_path } => {
                if index_path.is_some() {
                    file.save_index()?;
                }
                file.close()
            }
            #[cfg(feature = "biosyntax")]
            Self::Colored(mut out) => out
                .writer
                .flush()
                .map_err(|error| format!("[qbix] could not flush colored SAM output: {error}")),
        }
    }
}

#[cfg(feature = "biosyntax")]
struct ColorSamWriter {
    writer: std::io::BufWriter<Box<dyn std::io::Write>>,
    line_no: u64,
}

#[cfg(feature = "biosyntax")]
impl ColorSamWriter {
    fn open(output_path: &str, header: Option<&Header>) -> Result<Self> {
        let writer: Box<dyn std::io::Write> = if output_path == "-" {
            Box::new(std::io::stdout())
        } else {
            Box::new(
                std::fs::File::create(output_path)
                    .map_err(|e| format!("[qbix] could not open SAM output: {output_path}: {e}"))?,
            )
        };
        let mut out = Self {
            writer: std::io::BufWriter::new(writer),
            line_no: 0,
        };
        if let Some(header) = header {
            out.write_header(header)?;
        }
        Ok(out)
    }

    fn write_header(&mut self, header: &Header) -> Result<()> {
        for line in header.text()?.split(|byte| *byte == b'\n') {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if !line.is_empty() {
                self.write_line(line)?;
            }
        }
        Ok(())
    }

    fn write_record(&mut self, header: &Header, rec: &BamRecord) -> Result<()> {
        let line = rec.format_sam(header)?;
        self.write_line(&line)
    }

    fn write_line(&mut self, line: &[u8]) -> Result<()> {
        let rendered = crate::biosyntax::render_sam_ansi(line, self.line_no)?;
        self.writer
            .write_all(&rendered)
            .map_err(|e| format!("[qbix] could not write colored SAM output: {e}"))?;
        self.writer
            .write_all(b"\n")
            .map_err(|e| format!("[qbix] could not write colored SAM output: {e}"))?;
        self.line_no += 1;
        Ok(())
    }
}

fn should_color(output_format: OutputFormat, color_mode: ColorMode, output_path: &str) -> bool {
    should_color_with_terminal(
        output_format,
        color_mode,
        output_path,
        std::io::stdout().is_terminal(),
    )
}

fn should_color_with_terminal(
    output_format: OutputFormat,
    color_mode: ColorMode,
    output_path: &str,
    stdout_is_terminal: bool,
) -> bool {
    if output_format != OutputFormat::Sam {
        return false;
    }
    match color_mode {
        #[cfg(feature = "biosyntax")]
        ColorMode::Never => false,
        #[cfg(feature = "biosyntax")]
        ColorMode::Always => true,
        ColorMode::Auto => cfg!(feature = "biosyntax") && output_path == "-" && stdout_is_terminal,
    }
}

pub(crate) fn show_index(input_index: &str) -> Result<()> {
    let index = Index::load(None, Some(input_index), None)?;
    let stdout = std::io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    for record in index.iter_records() {
        let record = record?;
        if let Err(error) = writeln!(out, "{}\t{}", record.qhash, record.file_offset) {
            if error.kind() == std::io::ErrorKind::BrokenPipe {
                return Ok(());
            }
            return Err(format!("[qbix] show: could not write output: {error}"));
        }
    }
    if let Err(error) = out.flush() {
        if error.kind() == std::io::ErrorKind::BrokenPipe {
            return Ok(());
        }
        return Err(format!("[qbix] show: could not write output: {error}"));
    }
    Ok(())
}

pub(crate) fn check_index(
    input_bam: &str,
    input_index: Option<&str>,
    threads: usize,
    verbose: bool,
    mode: CheckMode,
) -> Result<()> {
    let bam = HtsFile::open(input_bam, "r")
        .map_err(|_| "[qbix] check: could not open BAM file".to_string())?;
    bam.set_threads(threads)
        .map_err(|e| e.replace("[qbix]", "[qbix] check:"))?;
    let header = bam
        .read_header()
        .map_err(|_| "[qbix] check: could not read BAM header".to_string())?;
    let bam_metadata = BamMetadata::from_bam(input_bam, header.text_hash()?)
        .map_err(|e| e.replace("[qbix]", "[qbix] check:"))?;
    let index = Index::load(Some(input_bam), input_index, Some(bam_metadata))
        .map_err(|e| e.replace("[qbix]", "[qbix] check:"))?;
    if mode == CheckMode::Quick {
        eprintln!("[qbix] check: ok (quick, {} records)", index.record_count());
        return Ok(());
    }

    index
        .validate_full_structure()
        .map_err(|e| e.replace("[qbix]", "[qbix] check:"))?;

    bam.set_bgzf_cache_size(BGZF_CACHE_SIZE)
        .map_err(|e| e.replace("[qbix]", "[qbix] check:"))?;
    let rec =
        BamRecord::new().map_err(|_| "[qbix] check: could not allocate BAM record".to_string())?;

    let mut checked = 0usize;
    for record in index.iter_records() {
        let record = record?;
        bam.read_record_at(&header, &rec, record.file_offset)
            .map_err(|e| e.replace("[qbix]", "[qbix] check:"))?;
        let got = rec.qname()?;
        let got_hash = qname_hash64(got.as_bytes());
        if verbose {
            eprintln!("[qbix] check: {} {}", record.qhash, got_hash);
        }
        if got_hash != record.qhash {
            return Err(
                "[qbix] check: lookup returned a record with the wrong read name hash".to_string(),
            );
        }
        checked += 1;
        if !verbose && checked.is_multiple_of(1_000_000) {
            eprintln!("[qbix] check: checked {checked} records...");
        }
    }
    eprintln!("[qbix] check: ok (full, {checked} records)");
    Ok(())
}

pub(crate) fn stats_index(
    input_bam: &str,
    input_index: Option<&str>,
    format: StatsFormat,
) -> Result<()> {
    let index_path = generate_index_filename(Some(input_bam), input_index)?;
    let index_size = std::fs::metadata(&index_path)
        .map_err(|e| format!("[qbix] could not stat index file '{index_path}': {e}"))?
        .len();
    let index = Index::load(Some(input_bam), input_index, None)?;
    let stats = compute_qname_hash_stats(&index)?;

    match format {
        StatsFormat::Text => print_stats_text(input_bam, &index_path, index_size, &index, &stats),
        StatsFormat::Json => print_stats_json(input_bam, &index_path, index_size, &index, &stats),
    }
}

struct QnameHashStats {
    records: usize,
    distinct_hashes: usize,
    singleton_hashes: usize,
    pair_hashes: usize,
    multi_hashes: usize,
    max_records_per_hash: usize,
    mean_records_per_hash: f64,
    qbi1_estimated_size: u64,
    qbi2_p8_estimated_size: u64,
    qbi2_p12_estimated_size: u64,
    qbi2_p16_estimated_size: u64,
}

fn compute_qname_hash_stats(index: &Index) -> Result<QnameHashStats> {
    let records = index.record_count();
    let mut distinct_hashes = 0usize;
    let mut singleton_hashes = 0usize;
    let mut pair_hashes = 0usize;
    let mut multi_hashes = 0usize;
    let mut max_records_per_hash = 0usize;

    for group in index.iter_hash_groups() {
        let (_, run_len) = group?;
        distinct_hashes += 1;
        max_records_per_hash = max_records_per_hash.max(run_len);
        match run_len {
            1 => singleton_hashes += 1,
            2 => pair_hashes += 1,
            _ => multi_hashes += 1,
        }
    }

    let mean_records_per_hash = if distinct_hashes == 0 {
        0.0
    } else {
        records as f64 / distinct_hashes as f64
    };

    Ok(QnameHashStats {
        records,
        distinct_hashes,
        singleton_hashes,
        pair_hashes,
        multi_hashes,
        max_records_per_hash,
        mean_records_per_hash,
        qbi1_estimated_size: estimated_qbi1_size(records)?,
        qbi2_p8_estimated_size: estimated_qbi2_size(records, distinct_hashes, 8)?,
        qbi2_p12_estimated_size: estimated_qbi2_size(records, distinct_hashes, 12)?,
        qbi2_p16_estimated_size: estimated_qbi2_size(records, distinct_hashes, 16)?,
    })
}

fn print_stats_text(
    input_bam: &str,
    index_path: &str,
    index_size: u64,
    index: &Index,
    stats: &QnameHashStats,
) -> Result<()> {
    let metadata = index
        .bam_metadata()
        .ok_or_else(|| "[qbix] index metadata is unavailable".to_string())?;
    println!("Records:\t{}", stats.records);
    println!("Distinct read-name hashes:\t{}", stats.distinct_hashes);
    println!("Records per hash:");
    println!(
        "  1 (singletons):\t{} ({:.1}%)",
        stats.singleton_hashes,
        percent(stats.singleton_hashes, stats.distinct_hashes)
    );
    println!(
        "  2 (pairs):\t{} ({:.1}%)",
        stats.pair_hashes,
        percent(stats.pair_hashes, stats.distinct_hashes)
    );
    println!(
        "  3+ (multi/suppl.):\t{} ({:.1}%)",
        stats.multi_hashes,
        percent(stats.multi_hashes, stats.distinct_hashes)
    );
    println!("  max:\t{}", stats.max_records_per_hash);
    println!("  mean:\t{:.2}", stats.mean_records_per_hash);
    println!("Estimated index sizes:");
    println!("  QBI1:\t{}", stats.qbi1_estimated_size);
    println!(
        "  QBI2 (P=8):\t{} ({:.1}% vs QBI1)",
        stats.qbi2_p8_estimated_size,
        estimated_saving(stats.qbi1_estimated_size, stats.qbi2_p8_estimated_size)
    );
    println!(
        "  QBI2 (P=12):\t{} ({:.1}% vs QBI1)",
        stats.qbi2_p12_estimated_size,
        estimated_saving(stats.qbi1_estimated_size, stats.qbi2_p12_estimated_size)
    );
    println!(
        "  QBI2 (P=16):\t{} ({:.1}% vs QBI1)",
        stats.qbi2_p16_estimated_size,
        estimated_saving(stats.qbi1_estimated_size, stats.qbi2_p16_estimated_size)
    );
    println!(
        "  Smallest QBI2 layout:\tP={}",
        smallest_qbi2_radix_bits(stats)
    );
    println!("Index metadata:");
    println!("  BAM:\t{input_bam}");
    println!("  Index:\t{index_path}");
    println!("  Format:\t{}", index.format().name());
    if let Some(radix_bits) = index.qbi2_radix_bits() {
        println!("  QBI2 radix bits:\t{radix_bits}");
    }
    println!("  Index size:\t{index_size}");
    println!("  BAM size:\t{}", metadata.size());
    println!("  BAM mtime ns:\t{}", metadata.mtime());
    println!("  Header hash:\t0x{:016x}", metadata.header_hash());
    Ok(())
}

fn print_stats_json(
    input_bam: &str,
    index_path: &str,
    index_size: u64,
    index: &Index,
    stats: &QnameHashStats,
) -> Result<()> {
    let metadata = index
        .bam_metadata()
        .ok_or_else(|| "[qbix] index metadata is unavailable".to_string())?;
    println!("{{");
    println!("  \"bam\": \"{}\",", json_escape(input_bam));
    println!("  \"index\": \"{}\",", json_escape(index_path));
    println!("  \"format\": \"{}\",", index.format().name());
    match index.qbi2_radix_bits() {
        Some(radix_bits) => println!("  \"qbi2_radix_bits\": {radix_bits},"),
        None => println!("  \"qbi2_radix_bits\": null,"),
    }
    println!("  \"records\": {},", stats.records);
    println!("  \"distinct_qname_hashes\": {},", stats.distinct_hashes);
    println!("  \"records_per_hash\": {{");
    println!("    \"singletons\": {},", stats.singleton_hashes);
    println!("    \"pairs\": {},", stats.pair_hashes);
    println!("    \"multi_or_supplementary\": {},", stats.multi_hashes);
    println!("    \"max\": {},", stats.max_records_per_hash);
    println!("    \"mean\": {:.6}", stats.mean_records_per_hash);
    println!("  }},");
    println!("  \"estimated_sizes\": {{");
    println!("    \"qbi1\": {},", stats.qbi1_estimated_size);
    println!("    \"qbi2_p8\": {},", stats.qbi2_p8_estimated_size);
    println!("    \"qbi2_p12\": {},", stats.qbi2_p12_estimated_size);
    println!("    \"qbi2_p16\": {}", stats.qbi2_p16_estimated_size);
    println!("  }},");
    println!(
        "  \"smallest_qbi2_radix_bits\": {},",
        smallest_qbi2_radix_bits(stats)
    );
    println!("  \"estimated_saving_percent\": {{");
    println!(
        "    \"qbi2_p8\": {:.6},",
        estimated_saving(stats.qbi1_estimated_size, stats.qbi2_p8_estimated_size)
    );
    println!(
        "    \"qbi2_p12\": {:.6},",
        estimated_saving(stats.qbi1_estimated_size, stats.qbi2_p12_estimated_size)
    );
    println!(
        "    \"qbi2_p16\": {:.6}",
        estimated_saving(stats.qbi1_estimated_size, stats.qbi2_p16_estimated_size)
    );
    println!("  }},");
    println!("  \"index_size\": {index_size},");
    println!("  \"bam_size\": {},", metadata.size());
    println!("  \"bam_mtime_ns\": {},", metadata.mtime());
    println!("  \"header_hash\": \"0x{:016x}\"", metadata.header_hash());
    println!("}}");
    Ok(())
}

fn percent(count: usize, total: usize) -> f64 {
    if total == 0 {
        0.0
    } else {
        count as f64 * 100.0 / total as f64
    }
}

fn estimated_saving(qbi1: u64, qbi2: u64) -> f64 {
    if qbi1 == 0 {
        0.0
    } else {
        (qbi1 as f64 - qbi2 as f64) * 100.0 / qbi1 as f64
    }
}

fn smallest_qbi2_radix_bits(stats: &QnameHashStats) -> u8 {
    [
        (8, stats.qbi2_p8_estimated_size),
        (12, stats.qbi2_p12_estimated_size),
        (16, stats.qbi2_p16_estimated_size),
    ]
    .into_iter()
    .min_by_key(|(_, size)| *size)
    .map(|(bits, _)| bits)
    .unwrap_or(8)
}

fn json_escape(value: &str) -> String {
    let mut escaped = String::new();
    for ch in value.chars() {
        match ch {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            ch if ch.is_control() => escaped.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => escaped.push(ch),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::{
        should_color_with_terminal, ColorMode, OldIndexBackups, OutputFormat, NEXT_INDEX_BACKUP_ID,
    };
    use std::fs;
    use std::sync::atomic::Ordering;

    #[test]
    fn old_indexes_are_restored_before_bam_publication() {
        let directory = std::env::temp_dir().join(format!(
            "qbix-restore-index-test-{}-{}",
            std::process::id(),
            NEXT_INDEX_BACKUP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&directory).unwrap();
        let bam = directory.join("output.bam");
        let bai = format!("{}.bai", bam.display());
        let csi = format!("{}.csi", bam.display());
        fs::write(&bai, b"old BAI").unwrap();
        fs::write(&csi, b"old CSI").unwrap();
        let sidecars = [bai.clone(), csi.clone()];
        {
            let _backups = OldIndexBackups::stage(&sidecars).unwrap();
            assert!(!std::path::Path::new(&bai).exists());
            assert!(!std::path::Path::new(&csi).exists());
        }
        assert_eq!(fs::read(&bai).unwrap(), b"old BAI");
        assert_eq!(fs::read(&csi).unwrap(), b"old CSI");
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn old_index_symlinks_are_restored_across_directories() {
        use std::os::unix::fs::symlink;

        let directory = std::env::temp_dir().join(format!(
            "qbix-restore-index-links-test-{}-{}",
            std::process::id(),
            NEXT_INDEX_BACKUP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let source_dir = directory.join("source");
        let result_dir = directory.join("results");
        fs::create_dir_all(&source_dir).unwrap();
        fs::create_dir(&result_dir).unwrap();
        let target_bai = source_dir.join("target.bam.bai");
        let link_bai = result_dir.join("link.bam.bai");
        fs::write(&target_bai, b"old BAI").unwrap();
        symlink(&target_bai, &link_bai).unwrap();
        let sidecars = [
            link_bai.to_str().unwrap().to_string(),
            target_bai.to_str().unwrap().to_string(),
        ];
        {
            let _backups = OldIndexBackups::stage(&sidecars).unwrap();
            assert!(fs::symlink_metadata(&link_bai).is_err());
            assert!(!target_bai.exists());
        }
        assert!(fs::symlink_metadata(&link_bai)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(&target_bai).unwrap(), b"old BAI");
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn old_indexes_are_discarded_after_bam_publication() {
        let directory = std::env::temp_dir().join(format!(
            "qbix-discard-index-test-{}-{}",
            std::process::id(),
            NEXT_INDEX_BACKUP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&directory).unwrap();
        let bam = directory.join("output.bam");
        let bai = format!("{}.bai", bam.display());
        let sidecars = [bai.clone(), format!("{}.csi", bam.display())];
        fs::write(&bai, b"old BAI").unwrap();
        let mut backups = OldIndexBackups::stage(&sidecars).unwrap();
        backups.bam_published();
        backups.discard().unwrap();
        assert!(!std::path::Path::new(&bai).exists());
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 0);
        fs::remove_dir(directory).unwrap();
    }

    #[test]
    #[cfg(not(feature = "biosyntax"))]
    fn auto_color_falls_back_to_plain_without_biosyntax_even_on_terminal() {
        assert!(!should_color_with_terminal(
            OutputFormat::Sam,
            ColorMode::Auto,
            "-",
            true,
        ));
    }

    #[test]
    #[cfg(feature = "biosyntax")]
    fn auto_color_uses_biosyntax_for_terminal_sam_stdout() {
        assert!(should_color_with_terminal(
            OutputFormat::Sam,
            ColorMode::Auto,
            "-",
            true,
        ));
    }

    #[test]
    fn auto_color_leaves_pipes_files_and_bam_plain() {
        assert!(!should_color_with_terminal(
            OutputFormat::Sam,
            ColorMode::Auto,
            "-",
            false,
        ));
        assert!(!should_color_with_terminal(
            OutputFormat::Sam,
            ColorMode::Auto,
            "hits.sam",
            true,
        ));
        assert!(!should_color_with_terminal(
            OutputFormat::Bam,
            ColorMode::Auto,
            "-",
            true,
        ));
    }

    #[test]
    #[cfg(feature = "biosyntax")]
    fn explicit_color_modes_do_not_depend_on_terminal_detection() {
        assert!(should_color_with_terminal(
            OutputFormat::Sam,
            ColorMode::Always,
            "-",
            false,
        ));
        assert!(!should_color_with_terminal(
            OutputFormat::Sam,
            ColorMode::Never,
            "-",
            true,
        ));
    }
}
