use std::collections::{HashMap, HashSet};

use crate::content_system::types::{traits::EntryUtils, v1, v2, DepotEntry, FileList};

#[derive(Debug, Clone)]
pub struct Patch {
    pub(crate) product_id: String,
    pub(crate) diff: v2::DepotEntry,
    pub(crate) destination_file: v2::DepotEntry,
}

#[derive(Debug, Default, Clone)]
pub struct DiffReport {
    pub(crate) download: Vec<FileList>,
    pub(crate) patches: Vec<Patch>,
    pub(crate) directories: Vec<DepotEntry>,
    pub(crate) deleted: Vec<DepotEntry>,
    pub(crate) number_of_files: u32,
}

fn map_list(lists: &Vec<FileList>) -> HashMap<String, &DepotEntry> {
    let mut map = HashMap::new();
    for list in lists {
        for entry in &list.files {
            map.insert(entry.path().to_lowercase(), entry);
        }
    }
    map
}

pub fn diff(
    new_entries: Vec<FileList>,
    old_entries: Vec<FileList>,
    patches: Vec<FileList>,
) -> DiffReport {
    let new = map_list(&new_entries);
    let old = map_list(&old_entries);

    let mut deleted_paths: HashSet<String> = HashSet::new();
    let mut final_download: HashSet<String> = HashSet::from_iter(new.keys().cloned());
    let mut patched_files: HashSet<String> = HashSet::new();

    // Prepare report
    let mut report = DiffReport::default();

    if !patches.is_empty() {
        for list in patches {
            for patch in list.files {
                if let DepotEntry::V2(v2_entry) = patch {
                    let file_path = v2_entry.path();
                    let Some(new_file) = new.get(&file_path.to_lowercase()).cloned() else {
                        log::warn!("Patch target not in new entries: {}", file_path);
                        continue;
                    };

                    if let DepotEntry::V2(v2_file) = new_file {
                        patched_files.insert(file_path.to_lowercase());
                        let patch_report = Patch {
                            product_id: list.product_id.clone(),
                            diff: v2_entry,
                            destination_file: v2_file.to_owned(),
                        };
                        report.patches.push(patch_report);
                    }
                }
            }
        }
    }

    report.number_of_files += report.patches.len() as u32;

    for (old_path, old_entry) in &old {
        if !new.contains_key(old_path) {
            deleted_paths.insert(old_entry.path().to_lowercase());
        }
    }

    for (new_path, new_file) in new.iter() {
        let old_file = old.get(new_path);

        match (new_file, old_file) {
            // Any directory
            (DepotEntry::V1(v1::DepotEntry::Directory(_d)), _) => {
                report.directories.push((*new_file).clone())
            }
            (DepotEntry::V2(v2::DepotEntry::Directory(_d)), _) => {
                report.directories.push((*new_file).clone())
            }
            // Any new file
            (_file, None) => (),
            (
                DepotEntry::V1(v1::DepotEntry::File(nf)),
                Some(DepotEntry::V1(v1::DepotEntry::File(of))),
            ) => {
                if nf.hash() == of.hash() {
                    final_download.remove(new_path);
                }
            }
            (
                DepotEntry::V2(v2::DepotEntry::File(nf)),
                Some(DepotEntry::V1(v1::DepotEntry::File(of))),
            ) => {
                // If file is empty treat is as new
                if nf.chunks().is_empty() {
                    continue;
                }
                let new_checksum = match nf.md5() {
                    Some(md5) => md5.clone(),
                    None => match nf.chunks().first() {
                        Some(chunk) => chunk.md5().clone(),
                        None => continue,
                    },
                };

                if new_checksum == *of.hash() {
                    final_download.remove(new_path);
                }
            }
            (
                DepotEntry::V1(v1::DepotEntry::File(nf)),
                Some(DepotEntry::V2(v2::DepotEntry::File(of))),
            ) => {
                if *nf.size() == 0 {
                    continue;
                }
                let old_checksum = match of.md5() {
                    Some(md5) => md5.clone(),
                    None => match of.chunks().first() {
                        Some(chunk) => chunk.md5().clone(),
                        None => continue,
                    },
                };

                if old_checksum == *nf.hash() {
                    final_download.remove(new_path);
                }
            }
            (
                DepotEntry::V2(v2::DepotEntry::File(nf)),
                Some(DepotEntry::V2(v2::DepotEntry::File(of))),
            ) => {
                // If file is empty treat is as new
                if nf.chunks().is_empty() {
                    continue;
                }

                if patched_files.contains(new_path) {
                    final_download.remove(new_path);
                    continue;
                }

                // Re download file if there is only one chunk and it changed
                if let ([nf_chunk], [of_chunk]) =
                    (nf.chunks().as_slice(), of.chunks().as_slice())
                {
                    if nf_chunk.md5() == of_chunk.md5() {
                        final_download.remove(new_path);
                        continue;
                    }
                }

                // If sumarized checksum changed
                if (nf.md5().is_some() && of.md5().is_some() && nf.md5() == of.md5())
                    || (nf.sha256().is_some()
                        && of.sha256().is_some()
                        && nf.sha256() == of.sha256())
                {
                    final_download.remove(new_path);
                }
            }

            _ => log::warn!("Unimplemented case matched {:?} {:?}", new_file, old_file),
        }
    }

    drop(new);

    for file_list in new_entries {
        let mut new_list = FileList::new(file_list.product_id, Vec::new());
        new_list.is_dependency = file_list.is_dependency;
        new_list.is_global_dependency = file_list.is_global_dependency;
        let mut needs_sfc: bool = false;

        for entry in file_list.files {
            if final_download.remove(&entry.path().to_lowercase()) {
                if !needs_sfc {
                    if let DepotEntry::V2(v2::DepotEntry::File(file)) = &entry {
                        needs_sfc = file.sfc_ref().is_some()
                    }
                }
                new_list.files.push(entry);
            }
        }
        if needs_sfc {
            new_list.sfc = file_list.sfc;
        }
        if !new_list.files.is_empty() {
            report.number_of_files += new_list.files.len() as u32;
            report.download.push(new_list)
        }
    }

    // Track down deleted files
    for file_list in old_entries {
        for entry in file_list.files {
            if deleted_paths.contains(&entry.path().to_lowercase()) {
                report.deleted.push(entry);
            }
        }
    }

    report
}
