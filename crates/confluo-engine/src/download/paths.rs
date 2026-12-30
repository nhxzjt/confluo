//! Which partial file a download writes to, and keeping two downloads off the same one.

use super::*;

pub(super) struct Paths {
    pub(super) name: String,
    pub(super) part: PathBuf,
    pub(super) journal: PathBuf,
    /// Keeps other downloads in this process away from `part` until this one ends.
    _claim: Claim,
}

/// Partial files being written by downloads in this process. A second download of
/// the same link must neither adopt nor overwrite one of them.
pub(super) static IN_USE: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

pub(crate) struct Claim(PathBuf);

pub(crate) fn in_use(part: &Path) -> bool {
    IN_USE.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().any(|p| p == part)
}

pub(crate) fn claim_part(part: &Path) -> Option<Claim> {
    let mut busy = IN_USE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if busy.iter().any(|p| p == part) {
        return None;
    }
    busy.push(part.to_path_buf());
    Some(Claim(part.to_path_buf()))
}

impl Drop for Claim {
    fn drop(&mut self) {
        IN_USE.lock().unwrap_or_else(std::sync::PoisonError::into_inner).retain(|p| p != &self.0);
    }
}

pub(crate) struct Earlier {
    pub name: String,
    pub part: PathBuf,
    pub journal: Journal,
    pub claim: Claim,
}

pub(crate) fn earlier(
    dir: &Path,
    base: &str,
    link: &str,
    fits: impl Fn(&Journal, &Path) -> bool,
) -> Option<Earlier> {
    const MOST_ALIKE: u32 = 200;
    for name in (0..MOST_ALIKE).map(|n| name::numbered(base, n)) {
        let part = name::part_path(dir, &name);
        if !part.exists() {
            if dir.join(&name).exists() {
                continue;
            }
            return None;
        }
        let Some(journal) = journal::load(&journal::journal_path(&part)) else { continue };
        let same = journal.urls.first().is_some_and(|r| journal::same_link(r, link));
        if same
            && fits(&journal, &part)
            && let Some(claim) = claim_part(&part)
        {
            return Some(Earlier { name, part, journal, claim });
        }
    }
    None
}

/// Picks the file to write to: an interrupted download of the same link if there
/// is one, otherwise a name that collides with nothing.
pub(super) fn plan_paths(spec: &Spec, p: &Probe) -> (Paths, Option<Journal>) {
    let base = name::sanitize(spec.file_name.as_deref().or(p.file_name.as_deref()).unwrap_or("download"));
    let link = spec.urls.first().map(url::Url::as_str).unwrap_or_default();
    let alike = |a: &Option<String>, b: &Option<String>| a.is_none() || b.is_none() || a == b;
    let found = earlier(&spec.dir, &base, link, |j, part| {
        j.size == p.size
            && p.size.is_some()
            && p.ranges
            && alike(&j.etag, &p.etag)
            && alike(&j.last_modified, &p.last_modified)
            && std::fs::metadata(part).is_ok_and(|m| m.is_file() && p.size == Some(m.len()))
    });
    if let Some(Earlier { name, part, journal: known, claim }) = found {
        let journal = journal::journal_path(&part);
        return (Paths { name, part, journal, _claim: claim }, Some(known));
    }
    let mut busy = IN_USE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let name = name::unique(&spec.dir, &base, |f| {
        f.exists()
            || f.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                let part = name::part_path(&spec.dir, n);
                part.exists() || busy.contains(&part)
            })
    });
    let part = name::part_path(&spec.dir, &name);
    let journal = journal::journal_path(&part);
    busy.push(part.clone());
    let claim = Claim(part.clone());
    (Paths { name, part, journal, _claim: claim }, None)
}
