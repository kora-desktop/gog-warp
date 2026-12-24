use std::{collections::HashMap, fmt::Display};

use async_compression::tokio::bufread::ZlibDecoder;
use chrono::prelude::*;
use derive_getters::Getters;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;

use crate::{
    constants::domains::GOG_CDN,
    errors::{io_error, request_error, serde_error, zlib_error},
    utils::reqwest_exponential_backoff,
};

use super::dependencies::DependenciesManifest;

pub(crate) mod traits;
pub mod v1;
pub mod v2;

#[derive(Debug, Clone)]
pub struct FileList {
    pub(crate) product_id: String,
    pub(crate) is_dependency: bool,
    pub(crate) is_global_dependency: bool,
    pub(crate) files: Vec<DepotEntry>,
    pub(crate) sfc: Option<v2::SmallFilesContainer>,
}

impl FileList {
    pub fn try_new(
        product_id: String,
        files: Vec<DepotEntry>,
    ) -> Result<Self, crate::errors::Error> {
        validate_component(&product_id)?;
        for entry in &files {
            validate_entry(entry)?;
        }
        Ok(Self {
            product_id,
            is_dependency: false,
            is_global_dependency: false,
            files,
            sfc: None,
        })
    }

    pub(crate) fn new(product_id: String, files: Vec<DepotEntry>) -> Self {
        Self {
            product_id,
            is_dependency: false,
            is_global_dependency: false,
            files,
            sfc: None,
        }
    }

    pub fn set_sfc(
        &mut self,
        sfc: Option<v2::SmallFilesContainer>,
    ) -> Result<(), crate::errors::Error> {
        if let Some(sfc) = &sfc {
            if sfc.chunks().is_empty() {
                return Err(invalid_manifest(
                    "empty small files container".to_string(),
                ));
            }
            for chunk in sfc.chunks() {
                validate_chunk(chunk)?;
            }
        }
        self.sfc = sfc;
        Ok(())
    }

    pub fn product_id(&self) -> String {
        if self.is_dependency {
            String::from("dependency")
        } else {
            self.product_id.clone()
        }
    }
}

#[derive(Clone, Debug)]
pub enum DepotEntry {
    V1(v1::DepotEntry),
    V2(v2::DepotEntry),
}

impl traits::EntryUtils for DepotEntry {
    fn path(&self) -> String {
        match self {
            Self::V1(v1) => traits::EntryUtils::path(v1),
            Self::V2(v2) => traits::EntryUtils::path(v2),
        }
    }

    fn compressed_size(&self) -> i64 {
        match self {
            Self::V1(v1) => traits::EntryUtils::compressed_size(v1),
            Self::V2(v2) => traits::EntryUtils::compressed_size(v2),
        }
    }

    fn size(&self) -> i64 {
        match self {
            Self::V1(v1) => traits::EntryUtils::size(v1),
            Self::V2(v2) => traits::EntryUtils::size(v2),
        }
    }

    fn is_dir(&self) -> bool {
        match self {
            Self::V1(v1) => traits::EntryUtils::is_dir(v1),
            Self::V2(v2) => traits::EntryUtils::is_dir(v2),
        }
    }

    fn is_support(&self) -> bool {
        match self {
            Self::V1(v1) => traits::EntryUtils::is_support(v1),
            Self::V2(v2) => traits::EntryUtils::is_support(v2),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(untagged)]
pub enum Manifest {
    V1(v1::Manifest),
    V2(v2::Manifest),
}

impl Manifest {
    /// Returns base game id
    pub fn product_id(&self) -> String {
        match self {
            Self::V1(mv1) => mv1.product().root_game_id().clone(),
            Self::V2(mv2) => mv2.base_product_id().clone(),
        }
    }

    /// For V1 builds used to prepare secure links
    pub fn repository_timestamp(&self) -> Option<u32> {
        if let Self::V1(mv1) = self {
            return Some(*mv1.product().timestamp());
        }
        None
    }

    /// Gets game install directory name
    pub fn install_directory(&self) -> Result<String, crate::errors::Error> {
        let dir = match self {
            Self::V1(mv1) => mv1.product().install_directory().clone(),
            Self::V2(mv2) => mv2.install_directory().clone(),
        };
        validate_component(&dir)?;
        Ok(dir)
    }

    /// Whether the script interpreter is required
    pub fn needs_isi(&self) -> bool {
        if let Self::V2(mv2) = self {
            return *mv2.script_interpreter();
        }
        false
    }

    /// Lists available DLC ids for this build
    pub fn dlcs(&self) -> Vec<String> {
        match self {
            Self::V1(mv1) => mv1
                .product()
                .game_ids()
                .iter()
                .map(|p| p.game_id().to_owned())
                .filter(|p| p != mv1.product().root_game_id())
                .collect(),
            Self::V2(mv2) => mv2
                .products()
                .iter()
                .map(|p| p.product_id().to_owned())
                .filter(|p| p != mv2.base_product_id())
                .collect(),
        }
    }

    /// Lists dependencies ids required by the game  
    /// Note: Some dependencies are to be downloaded into game directory e.g DOSBOX.
    pub fn dependencies(&self) -> Vec<String> {
        match self {
            Self::V1(mv1) => {
                let mut dependencies = Vec::new();

                for depot in mv1.product().depots() {
                    if let v1::ManifestDepot::Redist { redist, .. } = depot {
                        dependencies.push(redist.to_owned());
                    }
                }

                dependencies
            }
            Self::V2(mv2) => mv2.dependencies().clone(),
        }
    }

    /// Returns languages supported by the build
    pub fn languages(&self) -> Vec<String> {
        let mut manifest_languages: Vec<String> = Vec::new();
        match self {
            Self::V1(mv1) => {
                for depot in mv1.product().depots() {
                    if let v1::ManifestDepot::Files { languages, .. } = depot {
                        let new_languages: Vec<String> = languages
                            .iter()
                            .filter(|lang| lang.to_lowercase() != "*")
                            .filter(|lang| !manifest_languages.contains(lang))
                            .cloned()
                            .collect();

                        manifest_languages.extend(new_languages);
                    }
                }
            }
            Self::V2(mv2) => {
                for depot in mv2.depots() {
                    let new_languages: Vec<String> = depot
                        .languages()
                        .iter()
                        .filter(|lang| lang.as_str() != "*")
                        .filter(|lang| !manifest_languages.contains(lang))
                        .cloned()
                        .collect();
                    manifest_languages.extend(new_languages);
                }
            }
        }
        manifest_languages
    }

    /// Returns a tuple of (compressed_size, decompressed_size)
    /// based on wanted language and dlcs
    /// The actual download size may slightly differ depending on the implementation
    /// Includes dependencies sizes if dependencies_manifest is provided
    pub fn install_size<I, V>(
        &self,
        language: &String,
        dlcs: I,
        dependenies_manifest: Option<&DependenciesManifest>,
    ) -> (u64, u64)
    where
        I: IntoIterator<Item = V> + Copy,
        V: AsRef<str>,
    {
        let mut download_size: u64 = 0;
        let mut install_size: u64 = 0;

        match self {
            Self::V1(mv1) => {
                let root_game_id = mv1.product().root_game_id();
                for depot in mv1.product().depots() {
                    if let v1::ManifestDepot::Files {
                        size,
                        languages,
                        game_ids,
                        ..
                    } = depot
                    {
                        // Check if depot is on wanted DLC list or if it's a base game
                        if !game_ids.contains(root_game_id)
                            && !dlcs
                                .into_iter()
                                .any(|dlc| game_ids.iter().any(|id| id == dlc.as_ref()))
                        {
                            continue;
                        }
                        if languages.contains(&"*".to_string()) || languages.contains(language) {
                            if let Ok(size) = size.parse::<u64>() {
                                download_size = download_size.saturating_add(size);
                                install_size = install_size.saturating_add(size);
                            }
                        }
                    }
                }
            }
            Self::V2(mv2) => {
                let root_game_id = mv2.base_product_id();
                for depot in mv2.depots() {
                    // Check if depot is on wanted DLC list or if it's a base game
                    if depot.product_id() != root_game_id
                        && !dlcs
                            .into_iter()
                            .any(|dlc| depot.product_id() == dlc.as_ref())
                    {
                        continue;
                    }

                    if depot.languages().contains(&"*".to_string())
                        || depot.languages().contains(language)
                    {
                        download_size =
                            download_size.saturating_add(*depot.compressed_size() as u64);
                        install_size = install_size.saturating_add(*depot.size() as u64);
                    }
                }
            }
        }

        if let Some(manifest) = dependenies_manifest {
            let deps = self.dependencies();
            for dep in deps {
                for depot in &manifest.depots {
                    if depot.dependency_id == dep {
                        download_size = download_size.saturating_add(depot.compressed_size);
                        install_size = install_size.saturating_add(depot.size);
                        break;
                    }
                }
            }
        }

        (download_size, install_size)
    }

    pub async fn get_depots<I, V>(
        &self,
        reqwest_client: &Client,
        language: &String,
        dlcs: I,
    ) -> Result<Vec<FileList>, crate::Error>
    where
        I: IntoIterator<Item = V> + Copy,
        V: AsRef<str>,
    {
        let mut depots = Vec::new();
        match self {
            Self::V1(mv1) => {
                let root_game_id = mv1.product().root_game_id();
                for depot in mv1.product().depots() {
                    if let v1::ManifestDepot::Files {
                        languages,
                        game_ids,
                        manifest,
                        ..
                    } = depot
                    {
                        // Check if depot is on wanted DLC list or if it's a base game
                        if !game_ids.contains(root_game_id)
                            && !dlcs
                                .into_iter()
                                .any(|dlc| game_ids.iter().any(|id| id == dlc.as_ref()))
                        {
                            continue;
                        }

                        if !languages.contains(&"*".to_string()) && !languages.contains(language) {
                            continue;
                        }

                        let Some(game_id) = game_ids.first() else {
                            continue;
                        };
                        validate_url_segment(game_id)?;
                        validate_url_segment(manifest)?;

                        let url = format!(
                            "{}/content-system/v1/manifests/{}/windows/{}/{}",
                            GOG_CDN,
                            game_id,
                            mv1.product().timestamp(),
                            manifest
                        );
                        let response = reqwest_exponential_backoff(reqwest_client.get(url))
                            .await
                            .map_err(request_error)?;

                        let json_data: v1::DepotDetails =
                            response.json().await.map_err(request_error)?;
                        let files = json_data
                            .depot
                            .dissolve()
                            .1
                            .into_iter()
                            .map(DepotEntry::V1)
                            .collect();

                        depots.push(FileList::try_new(game_id.to_string(), files)?);
                    }
                }
            }
            Self::V2(mv2) => {
                let root_game_id = mv2.base_product_id();
                for depot in mv2.depots() {
                    // Check if depot is on wanted DLC list or if it's a base game
                    if depot.product_id() != root_game_id
                        && !dlcs
                            .into_iter()
                            .any(|dlc| depot.product_id() == dlc.as_ref())
                    {
                        continue;
                    }

                    if !depot.languages().contains(&"*".to_string())
                        && !depot.languages().contains(language)
                    {
                        continue;
                    }

                    let galaxy_path = crate::utils::try_hash_to_galaxy_path(depot.manifest())?;
                    let url = format!("{}/content-system/v2/meta/{}", GOG_CDN, galaxy_path);
                    let response = reqwest_exponential_backoff(reqwest_client.get(url))
                        .await
                        .map_err(request_error)?;
                    let compressed_manifest = response.bytes().await.map_err(request_error)?;

                    let mut zlib = ZlibDecoder::new(&compressed_manifest[..]);
                    let mut buffer = Vec::new();

                    zlib.read_to_end(&mut buffer).await.map_err(zlib_error)?;

                    let json_data: v2::DepotDetails =
                        serde_json::from_slice(&buffer).map_err(serde_error)?;
                    let (entries, sfc) = json_data.depot.dissolve();
                    let entries = entries.into_iter().map(DepotEntry::V2).collect();
                    let mut f_list = FileList::try_new(depot.product_id().to_owned(), entries)?;
                    f_list.set_sfc(sfc)?;
                    depots.push(f_list);
                }
            }
        }
        Ok(depots)
    }
}

#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Windows,
    OsX,
    //Linux
}

impl Display for Platform {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::Windows => f.write_str("windows"),
            Self::OsX => f.write_str("osx"),
            //Self::Linux => f.write_str("linux"),
        }
    }
}

#[derive(Serialize, Deserialize, Getters, Debug)]
pub struct BuildResponse {
    total_count: u32,
    count: u32,
    items: Vec<Build>,
}

#[derive(Serialize, Deserialize, Getters, Clone, Debug)]
pub struct Build {
    build_id: String,
    product_id: String,
    os: Platform,
    branch: Option<String>,
    version_name: String,
    tags: Vec<String>,
    public: bool,
    date_published: DateTime<Utc>,
    generation: u32,
    urls: Vec<Endpoint>,
}

#[derive(Serialize, Deserialize, Getters, Clone, Debug)]
pub struct Endpoint {
    pub(crate) endpoint_name: String,
    #[serde(default)]
    pub(crate) url: String,
    pub(crate) url_format: String,
    pub(crate) parameters: HashMap<String, serde_json::Value>,
    pub(crate) priority: u32,
    pub(crate) max_fails: u32,
    pub(crate) supports_generation: Vec<u32>,
    pub(crate) fallback_only: bool,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct SizeInfo {
    pub disk_size: u64,
    pub download_size: u64,
}

fn invalid_manifest(msg: String) -> crate::errors::Error {
    io_error(std::io::Error::new(std::io::ErrorKind::InvalidInput, msg))
}

fn validate_hex(value: &str, len: usize, what: &str) -> Result<(), crate::errors::Error> {
    if value.len() != len || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid_manifest(format!("invalid {what}: {value:?}")));
    }
    Ok(())
}

pub(crate) fn validate_component(value: &str) -> Result<(), crate::errors::Error> {
    if value.is_empty()
        || value == "."
        || value == ".."
        || value.contains('/')
        || value.contains('\\')
        || value.contains('\0')
    {
        return Err(invalid_manifest(format!("invalid component: {value:?}")));
    }
    Ok(())
}

pub(crate) fn validate_url_segment(value: &str) -> Result<(), crate::errors::Error> {
    validate_component(value)?;
    if !value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(invalid_manifest(format!("invalid url segment: {value:?}")));
    }
    Ok(())
}

fn validate_relative_path(path: &str) -> Result<(), crate::errors::Error> {
    if path.is_empty() || path.contains('\0') {
        return Err(invalid_manifest(format!("invalid path: {path:?}")));
    }
    let normalized = path.replace('\\', "/");
    if normalized.starts_with('/') {
        return Err(invalid_manifest(format!("absolute path: {path:?}")));
    }
    let bytes = normalized.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(invalid_manifest(format!("drive path: {path:?}")));
    }
    let trimmed = normalized.trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(invalid_manifest(format!("invalid path: {path:?}")));
    }
    for component in trimmed.split('/') {
        if component.is_empty() || component == ".." {
            return Err(invalid_manifest(format!("escaping path: {path:?}")));
        }
    }
    Ok(())
}

fn validate_link_target(link_path: &str, target: &str) -> Result<(), crate::errors::Error> {
    if target.is_empty() || target.contains('\0') {
        return Err(invalid_manifest(format!("invalid link target: {target:?}")));
    }
    let normalized = target.replace('\\', "/");
    if normalized.starts_with('/') {
        return Err(invalid_manifest(format!("absolute link target: {target:?}")));
    }
    let bytes = normalized.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(invalid_manifest(format!("drive link target: {target:?}")));
    }
    let link_normalized = link_path.replace('\\', "/");
    let mut depth = link_normalized
        .trim_end_matches('/')
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .count()
        .saturating_sub(1);
    for component in normalized.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                if depth == 0 {
                    return Err(invalid_manifest(format!(
                        "link target escapes root: {link_path:?} -> {target:?}"
                    )));
                }
                depth -= 1;
            }
            _ => depth += 1,
        }
    }
    Ok(())
}

fn validate_chunk(chunk: &v2::Chunk) -> Result<(), crate::errors::Error> {
    validate_hex(chunk.md5(), 32, "chunk md5")?;
    validate_hex(chunk.compressed_md5(), 32, "chunk compressed_md5")
}

fn validate_entry(entry: &DepotEntry) -> Result<(), crate::errors::Error> {
    match entry {
        DepotEntry::V1(v1::DepotEntry::File(f)) => {
            validate_relative_path(f.path())?;
            if !f.hash().is_empty() {
                validate_hex(f.hash(), 32, "file hash")?;
            }
        }
        DepotEntry::V1(v1::DepotEntry::Directory(d)) => {
            validate_relative_path(d.path())?;
        }
        DepotEntry::V2(v2::DepotEntry::File(f)) => {
            validate_relative_path(f.path())?;
            if let Some(md5) = f.md5() {
                validate_hex(md5, 32, "file md5")?;
            }
            if let Some(sha256) = f.sha256() {
                validate_hex(sha256, 64, "file sha256")?;
            }
            for chunk in f.chunks() {
                validate_chunk(chunk)?;
            }
        }
        DepotEntry::V2(v2::DepotEntry::Directory(d)) => {
            validate_relative_path(d.path())?;
        }
        DepotEntry::V2(v2::DepotEntry::Link(l)) => {
            validate_relative_path(l.path())?;
            validate_link_target(l.path(), l.target())?;
        }
        DepotEntry::V2(v2::DepotEntry::Diff(d)) => {
            validate_relative_path(d.path_source())?;
            validate_relative_path(d.path_target())?;
            validate_hex(d.md5_source(), 32, "diff md5_source")?;
            validate_hex(d.md5_target(), 32, "diff md5_target")?;
            validate_hex(d.md5(), 32, "diff md5")?;
            for chunk in d.chunks() {
                validate_chunk(chunk)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod validate_tests {
    use super::*;

    #[test]
    fn relative_paths() {
        assert!(validate_relative_path("a/b.txt").is_ok());
        assert!(validate_relative_path("a/b/").is_ok());
        assert!(validate_relative_path("../../evil").is_err());
        assert!(validate_relative_path("a/../../evil").is_err());
        assert!(validate_relative_path("..\\..\\evil").is_err());
        assert!(validate_relative_path("/etc/passwd").is_err());
        assert!(validate_relative_path("C:/evil").is_err());
        assert!(validate_component("").is_err());
        assert!(validate_component("12345").is_ok());
        assert!(validate_component("../x").is_err());
    }

    #[test]
    fn link_targets() {
        assert!(validate_link_target("lib/link.so", "../libfoo.so").is_ok());
        assert!(validate_link_target("link.so", "libfoo.so").is_ok());
        assert!(validate_link_target("link.so", "../evil").is_err());
        assert!(validate_link_target("lib/link.so", "../../evil").is_err());
        assert!(validate_link_target("lib/link.so", "/etc/passwd").is_err());
    }

    #[test]
    fn url_segments() {
        assert!(validate_url_segment("1207658924").is_ok());
        assert!(validate_url_segment("8fb0f61a-28c8-43fe-a63a-6538922e3086.json").is_ok());
        assert!(validate_url_segment("123?x=1").is_err());
        assert!(validate_url_segment("123#frag").is_err());
        assert!(validate_url_segment("../x").is_err());
        assert!(validate_url_segment("a b").is_err());
    }

    #[test]
    fn empty_sfc_rejected() {
        let sfc: v2::SmallFilesContainer =
            serde_json::from_str(r#"{"chunks":[]}"#).unwrap();
        let mut list = FileList::try_new("123".to_string(), Vec::new()).unwrap();
        assert!(list.set_sfc(Some(sfc)).is_err());
    }
}
