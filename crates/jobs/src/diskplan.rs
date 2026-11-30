//! What a partition job reads: its sources (partitions, and whole disks
//! as `disk:<id>`) turned into the parts of one backup.
//!
//! A disk is captured whole when the job names it, or names every
//! partition on it: then each partition is a part (a volume, or raw
//! sectors when there is no filesystem to read) and so is the space
//! around them: the partition tables at both ends, the boot code before
//! the first partition, and MBR extended boot records. Large unpartitioned
//! stretches are not read, only their first and last MiB (and EBRs).

use std::path::Path;

use btu_core::archive::{DiskInfo, PartKind};
use btu_core::snapshot::PartitionInfo;
use btu_scan::partitions::{self, DiskLayout, Partition};

const MIB: u64 = 1 << 20;
/// Gaps up to this size are read whole.
const WHOLE_GAP: u64 = 64 * MIB;

/// Where a part's bytes come from.
#[derive(Debug, Clone)]
pub enum Read {
    /// A volume, through a shadow copy when it can have one.
    Volume(Box<Partition>),
    /// Raw sectors of disk `number`.
    Disk { number: u32, offset: u64, len: u64 },
    /// Inside the disk file `file` (see [`crate::vdisk`]): part `part`,
    /// or with `None` the stretch `offset`, `len` of the disk.
    Virtual { file: String, part: Option<String>, offset: u64, len: u64 },
}

#[derive(Debug, Clone)]
pub struct PlanPart {
    pub kind: PartKind,
    /// [`DiskInfo::id`], or empty.
    pub disk: String,
    pub info: PartitionInfo,
    pub read: Read,
}

impl PlanPart {
    pub fn name(&self) -> String {
        match &self.read {
            Read::Volume(p) => p.name(),
            Read::Disk { number, offset, .. } if self.kind == PartKind::Gap => {
                format!("Disk {number} at {}", btu_scan::human_bytes(*offset))
            }
            Read::Disk { number, .. } => match self.info.partition_number {
                Some(n) => format!("Disk {number}, Part {n}"),
                None => format!("Disk {number}"),
            },
            Read::Virtual { file, part, offset, .. } => {
                let name = Path::new(file).file_name().map_or_else(|| file.clone(), |n| n.to_string_lossy().into_owned());
                match part {
                    Some(k) => format!("{name} {k}"),
                    None => format!("{name} at {}", btu_scan::human_bytes(*offset)),
                }
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Plan {
    pub parts: Vec<PlanPart>,
    pub disks: Vec<DiskInfo>,
    /// The virtual disks it reads, opened from a shadow copy.
    pub virt: Option<std::sync::Arc<crate::vdisk::Frozen>>,
}

impl Plan {
    /// Volume roots to snapshot (or read live).
    pub fn volumes(&self) -> Vec<&Partition> {
        self.parts
            .iter()
            .filter_map(|p| match &p.read {
                Read::Volume(v) => Some(v.as_ref()),
                Read::Disk { .. } | Read::Virtual { .. } => None,
            })
            .collect()
    }
}

/// Stretches of a gap `[a, b)` worth reading: all of a small one; of a
/// large one, its first and last MiB and a MiB at each of `ebrs` in it.
pub fn gap_reads(a: u64, b: u64, ebrs: &[u64]) -> Vec<(u64, u64)> {
    if b <= a {
        return Vec::new();
    }
    if b - a <= WHOLE_GAP {
        return vec![(a, b)];
    }
    let mut r = vec![(a, a + MIB), (b - MIB, b)];
    for &e in ebrs.iter().filter(|&&e| e >= a && e < b) {
        r.push((e, (e + MIB).min(b)));
    }
    btu_core::partition::merge_ranges(r)
}

/// The gaps of `layout`: everything outside its data partitions, as
/// stretches to read.
pub fn gaps(layout: &DiskLayout) -> Vec<(u64, u64)> {
    let ebrs: Vec<u64> = layout.entries.iter().filter(|e| e.container).map(|e| e.offset).collect();
    let mut out = Vec::new();
    let mut at = 0u64;
    for e in layout.data_entries() {
        out.extend(gap_reads(at, e.offset, &ebrs));
        at = at.max(e.offset + e.length);
    }
    out.extend(gap_reads(at, layout.size, &ebrs));
    out
}

fn style_name(s: &str) -> String {
    s.to_ascii_lowercase()
}

/// Turn a job's sources into the parts to read.
pub fn plan(sources: &[String]) -> Result<Plan, String> {
    plan_with(sources, false)
}

/// [`plan`], with `hyperv` as in [`crate::vdisk::Frozen::take`].
pub fn plan_with(sources: &[String], hyperv: bool) -> Result<Plan, String> {
    let (virt, sources): (Vec<String>, Vec<String>) = sources.iter().cloned().partition(|s| crate::vdisk::is_virtual(s));
    let mut plan = if sources.is_empty() { Plan::default() } else { plan_real(&sources)? };
    if !virt.is_empty() {
        plan_virtual(&virt, hyperv, &mut plan)?;
    }
    if plan.parts.is_empty() {
        return Err("nothing to back up".into());
    }
    Ok(plan)
}

/// Add what the disk-file sources `virt` name to `plan`: a whole disk as
/// its partitions and the space around them (like a physical disk), or
/// single partitions and logical volumes.
fn plan_virtual(virt: &[String], hyperv: bool, plan: &mut Plan) -> Result<(), String> {
    let files = crate::vdisk::disk_files(virt);
    let frozen = crate::vdisk::Frozen::take(&files, hyperv)?;
    for f in &files {
        let o = frozen.get(f).ok_or_else(|| format!("{f}: not opened"))?;
        let whole = virt.iter().filter_map(|s| crate::vdisk::split(s)).any(|v| v.file.eq_ignore_ascii_case(f) && v.part.is_none());
        let keys: Vec<String> = if whole {
            // Partitions themselves; logical volumes come with their partition.
            o.layout.parts.iter().filter(|p| matches!(p.place, btu_vdisk::parts::Place::Range { .. })).map(|p| p.key.clone()).collect()
        } else {
            let mut k: Vec<String> = Vec::new();
            for v in virt.iter().filter_map(|s| crate::vdisk::split(s)).filter(|v| v.file.eq_ignore_ascii_case(f)) {
                let key = v.part.unwrap_or_default();
                o.part(&key)?;
                if !k.contains(&key) {
                    k.push(key);
                }
            }
            k
        };
        let disk_id = o.disk_id();
        let mut parts = Vec::new();
        for key in keys {
            let p = o.part(&key)?;
            let kind = if p.fs.windows_reads() { PartKind::Volume } else { PartKind::Raw };
            parts.push(PlanPart {
                kind,
                disk: if whole { disk_id.clone() } else { String::new() },
                info: o.info(p, 0),
                read: Read::Virtual { file: f.clone(), part: Some(key.clone()), offset: p.start(&o.layout), len: p.len },
            });
        }
        if whole {
            let size = btu_vdisk::ReadAt::size(&*o.disk);
            let mut used: Vec<(u64, u64)> = parts.iter().map(|p| (p.info.offset, p.info.offset + p.info.size)).collect();
            used.sort_unstable();
            let mut at = 0;
            let mut gaps_found = Vec::new();
            for (a, b) in &used {
                if *a > at {
                    gaps_found.push((at, *a));
                }
                at = at.max(*b);
            }
            if at < size {
                gaps_found.push((at, size));
            }
            for (a, b) in gaps_found {
                for (x, y) in gap_reads(a, b, &[]) {
                    let info = PartitionInfo {
                        style: o.layout.style.to_string(),
                        offset: x,
                        size: y - x,
                        sector_size: o.disk.sector_size(),
                        ..Default::default()
                    };
                    parts.push(PlanPart {
                        kind: PartKind::Gap,
                        disk: disk_id.clone(),
                        info,
                        read: Read::Virtual { file: f.clone(), part: None, offset: x, len: y - x },
                    });
                }
            }
            parts.sort_by_key(|p| p.info.offset);
            plan.disks.push(DiskInfo {
                id: disk_id.clone(),
                number: 0,
                style: o.layout.style.to_uppercase(),
                size,
                sector_size: o.disk.sector_size(),
                model: o.name(),
                bus: "Virtual disk".into(),
                complete: true,
                used_end: used.iter().map(|u| u.1).max().unwrap_or(0),
            });
        }
        plan.parts.extend(parts);
    }
    plan.virt = Some(std::sync::Arc::new(frozen));
    Ok(())
}

fn plan_real(sources: &[String]) -> Result<Plan, String> {
    let all = partitions::list();
    let mut chosen: Vec<Partition> = Vec::new();
    let mut whole: Vec<u32> = Vec::new();
    for s in sources {
        if let Some(id) = partitions::parse_disk_source(s) {
            let n = partitions::find_disk(id)
                .ok_or_else(|| format!("disk {id} is not connected (or this needs administrator rights)"))?;
            if !whole.contains(&n) {
                whole.push(n);
            }
            continue;
        }
        let root = partitions::normalize_root(s).ok_or_else(|| format!("{s} is not a partition root"))?;
        let p = all
            .iter()
            .find(|p| p.root.eq_ignore_ascii_case(&root) || p.volume_guid.eq_ignore_ascii_case(&root))
            .cloned()
            .or_else(|| partitions::inspect(&root))
            .ok_or_else(|| format!("{root} was not found"))?;
        if !chosen.iter().any(|c| same_volume(c, &p)) {
            chosen.push(p);
        }
    }

    let mut disks: Vec<u32> = whole.clone();
    for p in &chosen {
        if let Some(n) = p.disk_number
            && !disks.contains(&n)
        {
            disks.push(n);
        }
    }
    disks.sort_unstable();

    let mut plan = Plan::default();
    let mut placed: Vec<usize> = Vec::new();
    for n in disks {
        let layout = partitions::layout(n);
        let Some(layout) = layout.filter(|l| !l.id.is_empty()) else {
            if whole.contains(&n) {
                return Err(format!("the partition table of disk {n} can't be read (this needs administrator rights)"));
            }
            continue;
        };
        let entries = layout.data_entries();
        let on_disk = |e: &partitions::LayoutEntry| {
            all.iter()
                .find(|p| p.disk_number == Some(n) && p.offset == e.offset)
                .cloned()
                .or_else(|| partitions::volume_at(n, e.offset))
                .filter(Partition::can_image)
        };
        let complete = whole.contains(&n)
            || entries.iter().all(|e| chosen.iter().any(|c| c.disk_number == Some(n) && c.offset == e.offset));
        let info = partitions::disk(n).unwrap_or_default();
        let style = layout.style.clone();
        let base = |offset: u64, size: u64| PartitionInfo {
            style: style_name(&style),
            disk_number: Some(n),
            offset,
            size,
            sector_size: layout.sector_size,
            ..Default::default()
        };
        let mut parts: Vec<PlanPart> = Vec::new();
        for e in &entries {
            let pick = chosen.iter().position(|c| c.disk_number == Some(n) && c.offset == e.offset);
            if let Some(i) = pick {
                placed.push(i);
            }
            let vol = match pick {
                Some(i) => Some(chosen[i].clone()),
                None if complete => on_disk(e),
                None => continue,
            };
            // A volume with no filesystem Windows reads (unformatted,
            // locked) is copied sector by sector.
            match vol.filter(|v| !v.filesystem.is_empty()) {
                Some(v) => parts.push(PlanPart {
                    kind: PartKind::Volume,
                    disk: layout.id.clone(),
                    info: volume_info(&v),
                    read: Read::Volume(Box::new(v)),
                }),
                None => {
                    let mut i = base(e.offset, e.length);
                    i.partition_number = Some(e.number);
                    if style.eq_ignore_ascii_case("GPT") {
                        i.partition_id = e.id.clone();
                        i.partition_type = e.kind.clone();
                    } else {
                        i.partition_id = e.kind.clone();
                    }
                    parts.push(PlanPart {
                        kind: PartKind::Raw,
                        disk: layout.id.clone(),
                        info: i,
                        read: Read::Disk { number: n, offset: e.offset, len: e.length },
                    });
                }
            }
        }
        if complete {
            for (a, b) in gaps(&layout) {
                parts.push(PlanPart {
                    kind: PartKind::Gap,
                    disk: layout.id.clone(),
                    info: base(a, b - a),
                    read: Read::Disk { number: n, offset: a, len: b - a },
                });
            }
            parts.sort_by_key(|p| p.info.offset);
            plan.disks.push(DiskInfo {
                id: layout.id.clone(),
                number: n,
                style: layout.style.clone(),
                size: layout.size,
                sector_size: layout.sector_size,
                model: info.model,
                bus: info.bus,
                complete: true,
                used_end: entries.iter().map(|e| e.offset + e.length).max().unwrap_or(0),
            });
        }
        plan.parts.extend(parts);
    }
    // Volumes not on a disk whose layout was read.
    for (i, p) in chosen.iter().enumerate() {
        if !placed.contains(&i) {
            plan.parts.push(PlanPart {
                kind: PartKind::Volume,
                disk: String::new(),
                info: volume_info(p),
                read: Read::Volume(Box::new(p.clone())),
            });
        }
    }
    if plan.parts.is_empty() {
        return Err("nothing to back up".into());
    }
    Ok(plan)
}

fn same_volume(a: &Partition, b: &Partition) -> bool {
    (!a.volume_guid.is_empty() && a.volume_guid.eq_ignore_ascii_case(&b.volume_guid))
        || a.root.eq_ignore_ascii_case(&b.root)
}

fn volume_info(p: &Partition) -> PartitionInfo {
    crate::runner::partition_info(&p.root, Some(p.clone()))
}

/// The part of `plan` that holds `path` (a backup destination), if any.
pub fn holding(plan: &Plan, path: &Path) -> Option<String> {
    let s = path.to_string_lossy();
    let root = partitions::normalize_root(&s[..s.len().min(3)])?;
    let dest = partitions::inspect(&root)?;
    plan.parts.iter().find_map(|p| match &p.read {
        Read::Volume(v) if same_volume(v.as_ref(), &dest) => Some(p.name()),
        Read::Disk { number, offset, len }
            if dest.disk_number == Some(*number) && dest.offset < offset + len && *offset < dest.offset + dest.size =>
        {
            Some(p.name())
        }
        // A backup file can't be inside a disk file.
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_gaps_are_read_whole_and_large_ones_at_their_ends() {
        assert_eq!(gap_reads(0, MIB, &[]), vec![(0, MIB)]);
        assert_eq!(gap_reads(5, 5, &[]), vec![]);
        let g = gap_reads(0, 1000 * MIB, &[]);
        assert_eq!(g, vec![(0, MIB), (999 * MIB, 1000 * MIB)]);
        // An EBR inside a large gap is read too.
        let g = gap_reads(0, 1000 * MIB, &[500 * MIB, 2000 * MIB]);
        assert_eq!(g, vec![(0, MIB), (500 * MIB, 501 * MIB), (999 * MIB, 1000 * MIB)]);
    }

    #[test]
    fn gaps_cover_everything_but_the_partitions() {
        let e = |number, offset, length, container| partitions::LayoutEntry {
            number,
            offset,
            length,
            container,
            ..Default::default()
        };
        let l = DiskLayout {
            size: 100 * MIB,
            entries: vec![e(1, MIB, 10 * MIB, false), e(2, 11 * MIB, 80 * MIB, false)],
            ..Default::default()
        };
        assert_eq!(gaps(&l), vec![(0, MIB), (91 * MIB, 100 * MIB)]);
        // MBR: a container is not data; the EBR space before a logical
        // partition is a gap.
        let l = DiskLayout {
            size: 100 * MIB,
            entries: vec![e(1, MIB, 10 * MIB, false), e(0, 11 * MIB, 89 * MIB, true), e(5, 12 * MIB, 88 * MIB, false)],
            ..Default::default()
        };
        assert_eq!(gaps(&l), vec![(0, MIB), (11 * MIB, 12 * MIB)]);
    }

    #[test]
    fn disk_sources_parse() {
        assert_eq!(partitions::parse_disk_source("disk:mbr-1234abcd"), Some("mbr-1234abcd"));
        assert_eq!(partitions::parse_disk_source("DISK:{x}"), Some("{x}"));
        assert_eq!(partitions::parse_disk_source("disk:"), None);
        assert_eq!(partitions::parse_disk_source("C:\\"), None);
    }
}
