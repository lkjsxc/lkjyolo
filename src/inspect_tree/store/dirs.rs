//! Resolve trusted grants and Git's linked-worktree layout without asking the
//! kernel to follow a pointer, a symlink or a parent component.
use super::*;
use std::path::{Component, PathBuf};

const READ: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);

pub(super) fn child(dir: &File, name: &str, flags: OFlags) -> Result<Option<File>> {
    if matches!(name, "" | "." | "..") || name.contains('/') {
        return Err(Unavailable);
    }
    match openat(dir, name, READ | flags, Mode::empty()) {
        Ok(fd) => Ok(Some(fd.into())),
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(_) => Err(Unavailable),
    }
}

fn descend(mut dir: File, path: &Path) -> Result<File> {
    for component in path.components() {
        let Component::Normal(name) = component else {
            return Err(Unavailable);
        };
        dir = openat(&dir, name, READ | OFlags::DIRECTORY, Mode::empty())
            .map_err(|_| Unavailable)?
            .into();
    }
    Ok(dir)
}

fn absolute(path: &Path) -> Result<File> {
    descend(
        File::open("/").map_err(|_| Unavailable)?,
        path.strip_prefix("/").map_err(|_| Unavailable)?,
    )
}

pub(super) fn regular(file: File) -> Result<File> {
    if !file.metadata().map_err(|_| Unavailable)?.is_file() {
        return Err(Unavailable);
    }
    Ok(file)
}

pub(super) fn contents(file: File, limit: usize) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    regular(file)?
        .take(limit as u64 + 1)
        .read_to_end(&mut data)
        .map_err(|_| Unavailable)?;
    if data.len() > limit {
        return Err(Limit);
    }
    Ok(data)
}

pub(super) fn text(file: File, limit: usize) -> Result<String> {
    String::from_utf8(contents(file, limit)?).map_err(|_| Unavailable)
}

fn pointer(file: File, prefix: &str) -> Result<PathBuf> {
    let data = text(file, 4096)?;
    let value = data.strip_prefix(prefix).ok_or(Unavailable)?;
    let value = value.strip_suffix('\n').unwrap_or(value);
    if value.is_empty() || value.contains(['\n', '\r', '\0']) {
        return Err(Unavailable);
    }
    Ok(value.into())
}

fn identity(file: &File) -> Result<(u64, u64)> {
    let meta = file.metadata().map_err(|_| Unavailable)?;
    Ok((meta.dev(), meta.ino()))
}

pub(super) struct Dirs {
    pub git: File,
    pub common: File,
    pub identity: [(u64, u64); 3],
}

impl Dirs {
    pub fn open(root: &Path, grant: Option<&Path>) -> Result<Self> {
        let dir = absolute(root)?;
        let root_id = identity(&dir)?;
        let git = match child(&dir, ".git", OFlags::empty())? {
            None => dir, // explicit bare repository
            Some(git) if git.metadata().map_err(|_| Unavailable)?.is_dir() => git,
            Some(file) => {
                let path = root.join(pointer(file, "gitdir: ")?);
                let worktrees = path.parent().ok_or(Unavailable)?;
                let common_path = worktrees.parent().ok_or(Unavailable)?;
                if worktrees.file_name() != Some("worktrees".as_ref())
                    || path.components().any(|c| c == Component::ParentDir)
                {
                    return Err(Unavailable);
                }
                // A distinct common grant is exact and scoped to this alias.
                let common = match grant {
                    Some(p) if p == common_path => absolute(p)?,
                    Some(_) => return Err(Unavailable),
                    None => descend(
                        dir,
                        common_path.strip_prefix(root).map_err(|_| Unavailable)?,
                    )?,
                };
                let git = descend(
                    common.try_clone().map_err(|_| Unavailable)?,
                    path.strip_prefix(common_path).map_err(|_| Unavailable)?,
                )?;
                let read =
                    |name| pointer(child(&git, name, OFlags::empty())?.ok_or(Unavailable)?, "");
                // Git writes ../.. here. Check it as a literal, never traverse it.
                let commondir = read("commondir")?;
                if !(commondir == Path::new("../..") || commondir == common_path)
                    || read("gitdir")? != root.join(".git")
                {
                    return Err(Unavailable);
                }
                return Ok(Self {
                    identity: [root_id, identity(&git)?, identity(&common)?],
                    git,
                    common,
                });
            }
        };
        if grant.is_some() || child(&git, "commondir", OFlags::empty())?.is_some() {
            return Err(Unavailable);
        }
        let id = identity(&git)?;
        Ok(Self {
            identity: [root_id, id, id],
            common: git.try_clone().map_err(|_| Unavailable)?,
            git,
        })
    }
}
