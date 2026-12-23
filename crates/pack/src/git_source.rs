//! Read committed files from a pinned Git checkout.
//!
//! Only committed regular blobs are read. Ignored or untracked files, symlinks
//! and working-tree edits must never be published under the pinned commit.

use std::{
    io::{BufRead, BufReader, Read, Write},
    path::Path,
    process::{Command, Stdio},
};

use anyhow::{bail, Context};

/// One path in the pinned commit's tree.
pub struct Entry {
    pub path: String,
    mode: String,
    hash: String,
}

impl Entry {
    pub fn is_regular(&self) -> bool {
        self.mode == "100644" || self.mode == "100755"
    }
}

/// List the tree of `root`'s HEAD, which must be exactly `revision`.
pub fn list(root: &Path, revision: &str) -> anyhow::Result<Vec<Entry>> {
    if revision.len() != 40 || git(root, &["rev-parse", "HEAD"])?.trim() != revision {
        bail!("checkout {root:?} does not match the pinned commit {revision}");
    }
    git(
        root,
        &["-c", "core.quotePath=false", "ls-tree", "-rz", "HEAD"],
    )?
    .split_terminator('\0')
    .map(|record| {
        let (metadata, path) = record.split_once('\t').context("invalid Git tree record")?;
        let (mode, object) = metadata
            .split_once(' ')
            .context("invalid Git tree record")?;
        let (_, hash) = object.rsplit_once(' ').context("missing object hash")?;
        Ok(Entry {
            path: path.to_owned(),
            mode: mode.to_owned(),
            hash: hash.to_owned(),
        })
    })
    .collect()
}

/// Every Git call goes through here: a replace ref would swap the content under
/// the pinned commit id.
fn command(root: &Path) -> Command {
    let mut command = Command::new("git");
    command.current_dir(root).env("GIT_NO_REPLACE_OBJECTS", "1");
    command
}

/// Pass the bytes of each entry to `visit`, in order.
pub fn read(
    root: &Path,
    entries: &[Entry],
    max_bytes: usize,
    mut visit: impl FnMut(&Entry, Vec<u8>) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let mut child = command(root)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().context("missing Git batch input")?;
    let mut output = BufReader::new(child.stdout.take().context("missing Git batch output")?);
    let result = (|| -> anyhow::Result<()> {
        for entry in entries {
            let (path, hash) = (&entry.path, &entry.hash);
            if !entry.is_regular() {
                bail!("not a regular committed file: {path}");
            }
            writeln!(input, "{hash}")?;
            let mut header = String::new();
            output.read_line(&mut header)?;
            let length: usize = header
                .trim_end()
                .strip_prefix(hash.as_str())
                .and_then(|rest| rest.strip_prefix(" blob "))
                .context("Git did not return the requested blob")?
                .parse()?;
            if !(1..=max_bytes).contains(&length) {
                bail!("invalid file size: {path}");
            }
            let mut bytes = vec![0; length];
            output.read_exact(&mut bytes)?;
            let mut delimiter = [0];
            output.read_exact(&mut delimiter)?;
            if delimiter != [b'\n'] {
                bail!("invalid Git batch delimiter");
            }
            visit(entry, bytes)?;
        }
        Ok(())
    })();
    drop(input);
    drop(output);
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    result?;
    if !status.success() {
        bail!("Git blob reader failed");
    }
    Ok(())
}

fn git(root: &Path, args: &[&str]) -> anyhow::Result<String> {
    let output = command(root).args(args).output()?;
    if !output.status.success() {
        bail!(
            "cannot verify checkout {root:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(String::from_utf8(output.stdout)?)
}
