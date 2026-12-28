//! `falcon export`: turn a camera's footage into an MP4 through an export
//! job (adr/0042) and download it.

use std::fs::Permissions;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use eyre::{Result, WrapErr as _, bail, ensure, eyre};
use falcon_client::types::{
    CreateExport, CreateExportRequired, CreateExportTimelapse, Export, ExportStatus,
    TimelapseVariant0, TimelapseVariant1,
};
use falcon_client::{ByteStream, Client, DateTime, DownloadExportStreamResponse};
use falcon_core::SignedManifest;
use tempfile::NamedTempFile;

use super::api::{body, describe, print_fields, print_json, print_table, printable, sent};
use super::args::{DestinationArgs, ExportArgs, ExportCommand};
use super::{block_on, cameras, session};

/// How often a job is looked at while it is waited for.
const POLL: Duration = Duration::from_secs(1);

/// Run `falcon export`.
///
/// # Errors
///
/// When not signed in, when the server refuses or fails the job, or when
/// the file cannot be written whole.
pub fn export(args: ExportArgs) -> Result<()> {
    if let ExportCommand::Verify {
        file,
        key,
        manifest,
    } = &args.command
    {
        return verify(file, key, manifest.as_deref(), args.remote.json);
    }
    let client = session::connect(&args.remote)?;
    block_on(run(&client, args))
}

async fn run(client: &Client, args: ExportArgs) -> Result<()> {
    let json = args.remote.json;
    match args.command {
        ExportCommand::Create {
            camera,
            from,
            to,
            speed,
            duration,
            output,
            force,
        } => {
            // Before the server is put to work for a file that cannot be
            // written.
            let file = output
                .map(|output| Destination::open(DestinationArgs { output, force }))
                .transpose()?;
            let camera = cameras::find(client, &camera).await?;
            let mut request = CreateExport::from(CreateExportRequired {
                from: from.into(),
                to: to.into(),
            });
            request.timelapse = sent(timelapse(speed, duration));
            let job = body(client.create_export(camera.id, request).await)?;
            match file {
                Some(file) => download(client, job, file, json).await,
                None if json => print_json(&job),
                None => {
                    println!("{} export {}", printable(job.status.as_str()), job.id);
                    Ok(())
                }
            }
        }
        ExportCommand::List => {
            let jobs = body(client.list_exports().await)?;
            if json {
                return print_json(&jobs);
            }
            let rows = jobs.into_iter().map(|job| {
                [
                    job.id.to_string(),
                    job.camera_id.to_string(),
                    time(&job.from),
                    time(&job.to),
                    job.status.as_str().into(),
                    job.size_bytes
                        .into_option()
                        .map(|bytes| bytes.to_string())
                        .unwrap_or_default(),
                ]
            });
            print_table(["ID", "CAMERA", "FROM", "TO", "STATUS", "BYTES"], rows);
            Ok(())
        }
        ExportCommand::Show { export } => {
            let job = body(client.get_export(export).await)?;
            if json {
                print_json(&job)
            } else {
                print_fields(&job)
            }
        }
        ExportCommand::Download {
            export,
            destination,
        } => {
            let file = Destination::open(destination)?;
            let job = body(client.get_export(export).await)?;
            download(client, job, file, json).await
        }
        ExportCommand::Key => {
            let key = body(client.export_signing_key().await)?;
            if json {
                return print_json(&key);
            }
            println!("{}", printable(&key.public_key));
            Ok(())
        }
        ExportCommand::Verify { .. } => bail!("verifying needs no server"),
        ExportCommand::Delete { export } => {
            let job = body(client.get_export(export).await)?;
            body(client.delete_export(export).await)?;
            if json {
                return print_json(&job);
            }
            println!("deleted export {export}");
            Ok(())
        }
    }
}

/// `time` as the command takes it.
fn time(time: &DateTime) -> String {
    time.to_timestamp()
        .map(|t| t.to_string())
        .unwrap_or_default()
}

/// The speed-up asked for, if any; clap refuses both.
fn timelapse(speed: Option<u32>, duration: Option<u32>) -> Option<CreateExportTimelapse> {
    speed
        .map(|speed| {
            CreateExportTimelapse::TimelapseVariant0(Box::new(TimelapseVariant0 { speed }))
        })
        .or_else(|| {
            duration.map(|duration_seconds| {
                CreateExportTimelapse::TimelapseVariant1(Box::new(TimelapseVariant1 {
                    duration_seconds,
                }))
            })
        })
}

/// Wait for `job`, then write its MP4 to `file`.
async fn download(client: &Client, job: Export, file: Destination, json: bool) -> Result<()> {
    // Refused before the download, not after it.
    let manifest = Destination::open(DestinationArgs {
        output: manifest_path(&file.path),
        force: file.force,
    })?;
    let job = finished(client, job).await?;
    let answer = client
        .download_export_stream(job.id, None)
        .await
        .map_err(|e| eyre!("{}", describe(&e)))?;
    let stream = match answer.into_inner() {
        DownloadExportStreamResponse::Status200(stream) => stream,
        DownloadExportStreamResponse::Status206(_) => {
            bail!("the server sent part of the export, which was not asked for")
        }
    };
    let (path, bytes) = file.write(stream, job.size_bytes.into_option()).await?;
    // The footage is worth having without it.
    match body(client.export_manifest(job.id).await) {
        Ok(signed) => {
            let text = serde_json::to_string_pretty(&signed).wrap_err("writing the manifest")?;
            manifest.write_all(text.as_bytes())?;
        }
        Err(e) => eprintln!("warning: this export has no signed manifest: {e}"),
    }
    if json {
        return print_json(&body(client.get_export(job.id).await)?);
    }
    println!("wrote {bytes} bytes to {}", path.display());
    Ok(())
}

/// Where the manifest of the export in `file` is kept.
fn manifest_path(file: &Path) -> PathBuf {
    let mut path = file.as_os_str().to_owned();
    path.push(".manifest.json");
    path.into()
}

/// Check `file` against its manifest and say what that states.
pub(super) fn verify(file: &Path, key: &str, manifest: Option<&Path>, json: bool) -> Result<()> {
    let path = manifest.map_or_else(|| manifest_path(file), Path::to_path_buf);
    let text = std::fs::read_to_string(&path)
        .wrap_err_with(|| format!("reading the manifest {}", path.display()))?;
    let signed: SignedManifest = serde_json::from_str(&text)
        .wrap_err_with(|| format!("{} is not a manifest", path.display()))?;
    let opened =
        std::fs::File::open(file).wrap_err_with(|| format!("reading {}", file.display()))?;
    let manifest = falcon_live::manifest::verify(opened, &signed, key)
        .map_err(|e| eyre!("{}: {}", file.display(), printable(&e.to_string())))?;
    if json {
        print_json(&manifest)
    } else {
        println!("{} is as the server exported it", file.display());
        print_fields(&manifest)
    }
}

/// `job` once it is ready, saying how far it is on stderr.
async fn finished(client: &Client, mut job: Export) -> Result<Export> {
    let id = job.id;
    loop {
        match &job.status {
            ExportStatus::Ready => return Ok(job),
            ExportStatus::Queued => eprintln!("export {id} is queued"),
            ExportStatus::Running => {
                let scanned = job.scanned_fragments.into_option().unwrap_or(0);
                let total = job.total_fragments.into_option().unwrap_or(0);
                eprintln!("export {id} has read {scanned} of {total} fragments");
            }
            ExportStatus::Failed => {
                let reason = job.error.into_option();
                bail!(
                    "export {id} failed: {}",
                    printable(reason.as_deref().unwrap_or("the server gave no reason"))
                );
            }
            ExportStatus::Unknown(status) => {
                bail!("export {id} is '{status}', which this version does not know");
            }
        }
        tokio::time::sleep(POLL).await;
        job = body(client.get_export(id).await)?;
    }
}

/// A temporary file in `dir` as open to other accounts as the file it is to
/// be: like the one it replaces, or as the umask has any new file.
fn stage(dir: &Path, replaced: Option<Permissions>) -> std::io::Result<NamedTempFile> {
    let mut builder = tempfile::Builder::new();
    // `tempfile` makes files for their owner alone unless told otherwise.
    #[cfg(unix)]
    builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o666));
    let staged = builder.tempfile_in(dir)?;
    if let Some(replaced) = replaced {
        staged.as_file().set_permissions(replaced)?;
    }
    Ok(staged)
}

/// Where a download goes. It is written under a temporary name beside its
/// place and takes that place once whole, so an interrupted one leaves
/// nothing that looks like an export.
#[derive(Debug)]
pub(super) struct Destination {
    staged: NamedTempFile,
    path: PathBuf,
    force: bool,
}

impl Destination {
    /// # Errors
    ///
    /// When something is already there and `force` does not say to replace
    /// it, when what is there is not a file, or when its directory cannot
    /// be written to.
    pub(super) fn open(args: DestinationArgs) -> Result<Self> {
        let DestinationArgs { output, force } = args;
        let replaced = std::fs::symlink_metadata(&output).ok();
        if let Some(there) = &replaced {
            ensure!(
                force,
                "{} already exists: pass --force to replace it",
                output.display()
            );
            ensure!(there.is_file(), "{} is not a file", output.display());
        }
        let dir = match output.parent() {
            Some(dir) if dir != Path::new("") => dir,
            _ => Path::new("."),
        };
        let staged = stage(dir, replaced.map(|there| there.permissions()))
            .wrap_err_with(|| format!("cannot write to {}", dir.display()))?;
        Ok(Self {
            staged,
            path: output,
            force,
        })
    }

    /// Write `stream`, which is to hold `expected` bytes, and put the file
    /// in place.
    async fn write(
        mut self,
        mut stream: ByteStream,
        expected: Option<u64>,
    ) -> Result<(PathBuf, u64)> {
        let mut written = 0;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| eyre!("the download broke off: {}", describe(&e)))?;
            self.staged
                .write_all(&chunk)
                .wrap_err_with(|| format!("writing {}", self.path.display()))?;
            written += chunk.len() as u64;
        }
        self.finish(written, expected)
    }

    /// Write `bytes`, and put the file in place.
    fn write_all(mut self, bytes: &[u8]) -> Result<()> {
        self.staged
            .write_all(bytes)
            .wrap_err_with(|| format!("writing {}", self.path.display()))?;
        self.finish(bytes.len() as u64, None).map(drop)
    }

    /// Put what was written in place.
    pub(super) fn finish(self, written: u64, expected: Option<u64>) -> Result<(PathBuf, u64)> {
        if let Some(expected) = expected {
            ensure!(
                written == expected,
                "the download ended after {written} of {expected} bytes"
            );
        }
        let placed = if self.force {
            self.staged.persist(&self.path)
        } else {
            self.staged.persist_noclobber(&self.path)
        };
        placed.wrap_err_with(|| format!("writing {}", self.path.display()))?;
        Ok((self.path, written))
    }
}
