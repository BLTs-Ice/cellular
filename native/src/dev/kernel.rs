//! Check the archived kernel changes. An optional checkout enables a full replay.
use anyhow::{ensure, Context, Result};
use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

fn text<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key]
        .as_str()
        .with_context(|| format!("Missing {key} in the series"))
}

fn is_commit(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn contains(data: &[u8], needle: &[u8]) -> bool {
    data.windows(needle.len()).any(|w| w == needle)
}

fn verify_series(root: &Path) -> Result<(Value, Vec<PathBuf>)> {
    let series: Value = serde_json::from_slice(&fs::read(root.join("series.json"))?)?;
    let folder = root.join("patches");
    let patches = series["patches"].as_array().context("Missing patches")?;
    let listed = patches
        .iter()
        .map(|p| Ok(text(p, "file")?.to_owned()))
        .collect::<Result<Vec<_>>>()?;
    let mut present = fs::read_dir(&folder)?
        .map(|e| Ok(e?.file_name().to_string_lossy().into_owned()))
        .collect::<Result<Vec<_>>>()?;
    present.sort();
    ensure!(
        !patches.is_empty() && listed == present,
        "Patch directory and series disagree"
    );
    ensure!(
        text(&patches[patches.len() - 1], "commit")? == text(&series, "revision")?,
        "Unexpected final commit"
    );
    for key in ["base", "revision", "tree"] {
        ensure!(is_commit(text(&series, key)?), "Invalid kernel reference");
    }
    let format = Regex::new(r"^([0-9]{4})-[a-z0-9-]+\.patch$")?;
    let mut paths = Vec::new();
    let mut seen = BTreeSet::new();
    for (number, (entry, name)) in (1..).zip(patches.iter().zip(&listed)) {
        let commit = text(entry, "commit")?;
        ensure!(
            format
                .captures(name)
                .is_some_and(|c| c[1] == format!("{number:04}")),
            "Invalid patch order"
        );
        ensure!(is_commit(commit) && seen.insert(commit), "Invalid commit");
        let file = folder.join(name);
        ensure!(
            fs::symlink_metadata(&file)?.is_file(),
            "Expected a regular file for {name}"
        );
        let content = fs::read(&file)?;
        ensure!(
            hex::encode(Sha256::digest(&content)) == text(entry, "sha256")?,
            "Checksum mismatch for {name}"
        );
        let marker = b"\ndiff --git ";
        let split = content.windows(marker.len()).position(|w| w == marker);
        let mail = &content[..split.unwrap_or(0)];
        ensure!(
            mail.starts_with(format!("From {commit} ").as_bytes())
                && split.is_some_and(|at| content.len() > at + marker.len()),
            "Unexpected format for {name}"
        );
        ensure!(
            contains(mail, b"\nSigned-off-by: ") && contains(mail, b"\nAssisted-by: LLM"),
            "Missing trailers in {name}"
        );
        paths.push(file);
    }
    Ok((series, paths))
}

/// Git without the caller's GIT_* settings, lazy fetches or replacement objects.
fn git(directory: &Path) -> Command {
    let mut c = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            c.env_remove(key);
        }
    }
    c.arg("-C")
        .arg(directory)
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_OPTIONAL_LOCKS", "0");
    c
}

fn output(c: &mut Command) -> Result<String> {
    let out = c.stderr(Stdio::inherit()).output()?;
    ensure!(out.status.success(), "git failed ({})", out.status);
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

fn replay(repo: &Path, series: &Value, paths: &[PathBuf]) -> Result<()> {
    // Only the objects from the reference repository are used. No operation
    // may change its index, worktree, refs or object database.
    let objects = output(git(repo).args([
        "rev-parse",
        "--path-format=absolute",
        "--git-path",
        "objects",
    ]))?;
    let scratch = tempfile::Builder::new()
        .prefix("cellular-kernel-")
        .tempdir()?;
    let work = scratch.path();
    output(git(work).args(["init", "-q", "--bare"]))?;
    let isolated = || {
        let mut c = git(work);
        c.env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &objects)
            .env("GIT_INDEX_FILE", work.join("scratch.index"));
        c
    };
    output(isolated().args(["read-tree", text(series, "base")?]))?;
    for path in paths {
        output(
            isolated()
                .args(["apply", "--cached", "--whitespace=error-all"])
                .arg(path),
        )?;
    }
    let tree = output(isolated().args(["write-tree", "--missing-ok"]))?;
    ensure!(
        tree == text(series, "tree")?,
        "Kernel tree mismatch ({tree})"
    );
    println!("Replayed tree {tree}");
    Ok(())
}

pub fn run(root: &Path, linux: Option<&Path>) -> Result<()> {
    let (series, paths) = verify_series(root)?;
    println!(
        "Verified {} kernel patches through {}",
        paths.len(),
        &text(&series, "revision")?[..12]
    );
    if let Some(repo) = linux {
        // Patch paths are absolute, so `git -C` does not affect them.
        replay(&repo.canonicalize()?, &series, &paths)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    //! Exercise snapshot checks and prove that replay leaves the caller's tree alone.
    use super::*;
    use serde_json::json;

    struct Fixture {
        root: tempfile::TempDir,
        source: PathBuf,
        patch: PathBuf,
    }

    impl Fixture {
        fn raw(&self, args: &[&str]) -> Vec<u8> {
            let out = git(&self.source)
                .args([
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "core.hooksPath=/dev/null",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}");
            out.stdout
        }
        fn git(&self, args: &[&str]) -> String {
            String::from_utf8(self.raw(args)).unwrap().trim().to_owned()
        }
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let source = root.path().join("source");
            let patch = root.path().join("patches/0001-example.patch");
            fs::create_dir(&source).unwrap();
            fs::create_dir(patch.parent().unwrap()).unwrap();
            let f = Self {
                root,
                source,
                patch,
            };
            let sample = f.source.join("example");
            f.git(&["init", "-q", "--object-format=sha1"]);
            f.git(&["config", "user.name", "Example Author"]);
            f.git(&["config", "user.email", "example@example.org"]);
            fs::write(&sample, "first\n").unwrap();
            f.git(&["add", "example"]);
            f.git(&["commit", "-q", "-m", "Initial file"]);
            let base = f.git(&["rev-parse", "HEAD"]);
            fs::write(&sample, "second\n").unwrap();
            f.git(&[
                "commit",
                "-qas",
                "-m",
                "Change the sample\n\nAssisted-by: LLM",
            ]);
            let revision = f.git(&["rev-parse", "HEAD"]);
            let mail = f.raw(&["format-patch", "-1", "--stdout", "--no-signature"]);
            fs::write(&f.patch, &mail).unwrap();
            let series = json!({"base": base, "revision": revision,
                "tree": f.git(&["rev-parse", "HEAD^{tree}"]),
                "patches": [{"file": "0001-example.patch", "commit": revision,
                             "sha256": hex::encode(Sha256::digest(&mail))}]});
            fs::write(f.root.path().join("series.json"), series.to_string()).unwrap();
            f
        }
        fn verify(&self) -> Result<(Value, Vec<PathBuf>)> {
            verify_series(self.root.path())
        }
    }

    #[test]
    fn replay_is_isolated_from_staged_and_unstaged_work() -> Result<()> {
        let f = Fixture::new();
        let sample = f.source.join("example");
        fs::write(&sample, "pending\n")?;
        f.git(&["add", "example"]);
        fs::write(&sample, "more edits\n")?;
        let staged = f.git(&["write-tree"]);
        let (series, paths) = f.verify()?;
        replay(&f.source, &series, &paths)?;
        assert_eq!(f.git(&["write-tree"]), staged);
        assert_eq!(fs::read_to_string(&sample)?, "more edits\n");
        assert_eq!(f.git(&["rev-parse", "HEAD"]), series["revision"]);
        Ok(())
    }

    #[test]
    fn unexpected_tree_is_rejected() -> Result<()> {
        let f = Fixture::new();
        let (mut series, paths) = f.verify()?;
        series["tree"] = json!("0".repeat(40));
        let e = replay(&f.source, &series, &paths).unwrap_err();
        assert!(e.to_string().contains("tree mismatch"), "{e}");
        Ok(())
    }

    #[test]
    fn modified_or_missing_patch_is_rejected() -> Result<()> {
        let f = Fixture::new();
        let mut data = fs::read(&f.patch)?;
        data.push(b'\n');
        fs::write(&f.patch, data)?;
        let e = f.verify().unwrap_err();
        assert!(e.to_string().contains("Checksum mismatch"), "{e}");
        fs::remove_file(&f.patch)?;
        let e = f.verify().unwrap_err();
        assert!(e.to_string().contains("disagree"), "{e}");
        Ok(())
    }
}
