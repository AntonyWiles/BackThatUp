//! `manifest.csv`: one row per repository in a backup, with where its
//! newest copy is. The columns are the ones the earlier PowerShell script
//! wrote, so backups made by either are read by both.

use std::path::Path;

pub const COLUMNS: [&str; 11] = [
    "Source",
    "Repo",
    "Branch",
    "Commit",
    "CommitDate",
    "Files",
    "Refs",
    "Status",
    "BackupFolder",
    "RefsHash",
    "Notes",
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Row {
    /// `local-server` or `github`.
    pub source: String,
    /// The repo's name, `owner/name` for GitHub.
    pub repo: String,
    pub branch: String,
    pub commit: String,
    pub commit_date: String,
    pub files: u64,
    pub refs: u64,
    /// OK, WARN, FAILED, SKIPPED or UNCHANGED.
    pub status: String,
    /// The backup folder (its `yyyy-MM-dd_HHmmss` name) holding the copy.
    pub backup_folder: String,
    /// The fingerprint of every branch and tag tip when it was copied.
    pub refs_hash: String,
    pub notes: String,
}

impl Row {
    pub fn key(&self) -> String {
        format!("{}|{}", self.source, self.repo)
    }

    fn fields(&self) -> [String; 11] {
        [
            self.source.clone(),
            self.repo.clone(),
            self.branch.clone(),
            self.commit.clone(),
            self.commit_date.clone(),
            self.files.to_string(),
            self.refs.to_string(),
            self.status.clone(),
            self.backup_folder.clone(),
            self.refs_hash.clone(),
            self.notes.clone(),
        ]
    }
}

fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

pub fn write(path: &Path, rows: &[Row]) -> std::io::Result<()> {
    let mut out = COLUMNS.iter().map(|c| quote(c)).collect::<Vec<_>>().join(",");
    out.push_str("\r\n");
    for r in rows {
        out.push_str(&r.fields().iter().map(|f| quote(f)).collect::<Vec<_>>().join(","));
        out.push_str("\r\n");
    }
    std::fs::write(path, out)
}

/// Split CSV text into records of fields (quotes, doubled quotes and line
/// breaks inside quotes understood).
fn records(text: &str) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    let mut rec = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if quoted {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    field.push('"');
                    chars.next();
                } else {
                    quoted = false;
                }
            } else {
                field.push(c);
            }
            continue;
        }
        match c {
            '"' => quoted = true,
            ',' => rec.push(std::mem::take(&mut field)),
            '\r' => {}
            '\n' => {
                rec.push(std::mem::take(&mut field));
                out.push(std::mem::take(&mut rec));
            }
            _ => field.push(c),
        }
    }
    if !field.is_empty() || !rec.is_empty() {
        rec.push(field);
        out.push(rec);
    }
    out.retain(|r| !(r.len() == 1 && r[0].is_empty()));
    out
}

pub fn read(path: &Path) -> std::io::Result<Vec<Row>> {
    let raw = std::fs::read(path)?;
    let text = String::from_utf8_lossy(&raw);
    let text = text.trim_start_matches('\u{feff}');
    let mut recs = records(text).into_iter();
    let Some(head) = recs.next() else { return Ok(Vec::new()) };
    let col = |name: &str| head.iter().position(|h| h.eq_ignore_ascii_case(name));
    let idx: Vec<Option<usize>> = COLUMNS.iter().map(|c| col(c)).collect();
    Ok(recs
        .map(|r| {
            let get = |k: usize| idx[k].and_then(|i| r.get(i)).cloned().unwrap_or_default();
            Row {
                source: get(0),
                repo: get(1),
                branch: get(2),
                commit: get(3),
                commit_date: get(4),
                files: get(5).trim().parse().unwrap_or(0),
                refs: get(6).trim().parse().unwrap_or(0),
                status: get(7),
                backup_folder: get(8),
                refs_hash: get(9),
                notes: get(10),
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let rows = vec![Row {
            source: "github".into(),
            repo: "me/x".into(),
            notes: "Zip has 3 files, commit has 4 (\"export-ignore\"?), see\nnext".into(),
            files: 3,
            status: "WARN".into(),
            ..Default::default()
        }];
        let p = std::env::temp_dir().join(format!("btu-git-manifest-{}.csv", std::process::id()));
        write(&p, &rows).unwrap();
        assert_eq!(read(&p).unwrap(), rows);
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn reads_powershell_export() {
        let text = "\"Source\",\"Repo\",\"Branch\",\"Commit\",\"CommitDate\",\"Files\",\"Refs\",\"Status\",\"BackupFolder\",\"RefsHash\",\"Notes\"\r\n\"local-server\",\"app\",\"main\",\"abc\",\"2026-11-23 16:03:43 +1300\",\"12\",\"2\",\"OK\",\"2026-11-23_160500\",\"ff\",\"\"\r\n";
        let p = std::env::temp_dir().join(format!("btu-git-ps-{}.csv", std::process::id()));
        std::fs::write(&p, text).unwrap();
        let r = read(&p).unwrap();
        std::fs::remove_file(&p).unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].key(), "local-server|app");
        assert_eq!(r[0].files, 12);
        assert_eq!(r[0].backup_folder, "2026-11-23_160500");
    }
}
