//! The app package an administrator uploads to Teams: one bot, private chats, optional file permission.

use std::io::Write;
use std::path::{Path, PathBuf};

use clap::Args;
use flate2::write::DeflateEncoder;
use rawzip::{CompressionMethod, ZipArchiveWriter};
use serde_json::json;

use super::config::Teams;
use super::{Done, Fail};

const COLOR: &[u8] = include_bytes!("../../assets/teams-color.png");
const OUTLINE: &[u8] = include_bytes!("../../assets/teams-outline.png");

#[derive(Args)]
pub(super) struct Package {
    /// The new zip file
    file: PathBuf,
    /// The app's name in Teams, 30 characters at most
    #[arg(long)]
    name: String,
    /// Who offers it, 32 characters at most
    #[arg(long)]
    developer: String,
    /// The page about the app
    #[arg(long, value_name = "URL")]
    website: String,
    /// The page that says what becomes of messages
    #[arg(long, value_name = "URL")]
    privacy: String,
    /// The page with the terms of use
    #[arg(long, value_name = "URL")]
    terms: String,
    /// Request File.ReadSelected.User for the trial, only from 15 January 2027
    #[arg(long)]
    file_permission: bool,
}

/// By Microsoft's schema 1.25.
fn manifest(p: &Package, t: &Teams) -> Done<Vec<u8>> {
    for (what, text, max) in [("--name", &p.name, 30), ("--developer", &p.developer, 32)] {
        if text.trim().is_empty() || text.chars().count() > max || text.chars().any(char::is_control) {
            return Err(Fail::operator(format!("{what}: 1 to {max} characters are needed")));
        }
    }
    for (what, url) in [("--website", &p.website), ("--privacy", &p.privacy), ("--terms", &p.terms)] {
        let good = |u: &http::Uri| u.scheme_str() == Some("https") && u.host().is_some_and(|h| !h.is_empty());
        if url.len() > 2048 || !url.parse().as_ref().is_ok_and(good) {
            return Err(Fail::operator(format!("{what}: an https:// address is needed")));
        }
    }
    let app = &t.own.app;
    let mut manifest = json!({
        "$schema": "https://developer.microsoft.com/en-us/json-schemas/teams/v1.25/MicrosoftTeams.schema.json",
        "manifestVersion": "1.25",
        "version": "1.0.0",
        "id": app,
        "developer": {"name": p.developer, "websiteUrl": p.website, "privacyUrl": p.privacy, "termsOfUseUrl": p.terms},
        "name": {"short": p.name},
        "description": {
            "short": "Write to us here. Members of our organization read and answer.",
            "full": "Write to us here. You need an invitation. Members of our organization read every message, and a reply \
                     comes only after they voted on it, so it can take a while.",
        },
        "icons": {"color": "color.png", "outline": "outline.png"},
        "accentColor": "#2F5D8C",
        "bots": [{"botId": app, "scopes": ["personal"], "supportsFiles": t.trial, "isNotificationOnly": false}],
    });
    if p.file_permission {
        if !t.trial { return Err(Fail::operator("--file-permission needs trial = true under [teams].")); }
        manifest["authorization"] = json!({"permissions": {"resourceSpecific": [
            {"name": "File.ReadSelected.User", "type": "Application"}
        ]}});
    }
    serde_json::to_vec_pretty(&manifest).map_err(|e| Fail::new(e.to_string()))
}

/// Packed, though little is gained: sizes that follow a file, as they do here, are common only so.
fn zipped(manifest: &[u8]) -> Result<Vec<u8>, rawzip::Error> {
    let mut out = Vec::new();
    let mut zip = ZipArchiveWriter::new(&mut out);
    for (name, bytes) in [("manifest.json", manifest), ("color.png", COLOR), ("outline.png", OUTLINE)] {
        let (mut entry, config) = zip.new_file(name).compression_method(CompressionMethod::DEFLATE).start()?;
        let mut file = config.wrap(DeflateEncoder::new(&mut entry, Default::default()));
        file.write_all(bytes)?;
        let (packed, sizes) = file.finish()?;
        packed.finish()?;
        entry.finish(sizes)?;
    }
    zip.finish()?;
    Ok(out)
}

pub(super) fn write(p: &Package, t: &Teams) -> Done<String> {
    let bytes = zipped(&manifest(p, t)?).map_err(|e| Fail::new(e.to_string()))?;
    let file: &Path = &p.file;
    crate::file::put(file, &bytes, false).map_err(|e| Fail::io(file.display(), e))?;
    Ok(format!("Written: {}. In Teams give it only to \"Specific users or groups\".", file.display()))
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use serde_json::Value;

    use super::*;
    use crate::control::config::tests::teams;

    fn package(name: &str, website: &str) -> Package {
        let text = |s: &str| s.to_owned();
        Package {
            file_permission: false, file: "app.zip".into(), name: text(name), developer: text("Example"), website: text(website),
            privacy: text("https://example.org/privacy"), terms: text("https://example.org/terms"),
        }
    }

    #[test]
    fn the_package_holds_one_bot_for_private_chats_and_asks_for_nothing_else() {
        let mut t = teams();
        t.trial = true;
        let bytes = zipped(&manifest(&package("Parcels", "https://example.org"), &t).unwrap_or_else(|e| panic!("{}", e.text))).expect("zip");
        let zip = rawzip::ZipArchive::from_slice(&bytes).expect("a zip");
        let mut entries = zip.entries();
        let mut files = std::collections::BTreeMap::new();
        while let Some(e) = entries.next_entry().expect("entry") {
            let name = String::from_utf8(e.file_path().as_ref().to_vec()).expect("name");
            let mut out = Vec::new();
            flate2::read::DeflateDecoder::new(zip.get_entry(e.wayfinder()).expect("file").data()).read_to_end(&mut out).expect("read");
            files.insert(name, out);
        }
        assert_eq!(files.len(), 3);
        let read = |name: &str| files[name].clone();
        // the header of a PNG names its size
        let size = |png: &[u8]| (png.starts_with(b"\x89PNG"), png[16..24].to_vec());
        assert_eq!(size(&read("color.png")), (true, [192u32.to_be_bytes(), 192u32.to_be_bytes()].concat()));
        assert_eq!(size(&read("outline.png")), (true, [32u32.to_be_bytes(), 32u32.to_be_bytes()].concat()));
        let v: Value = serde_json::from_slice(&read("manifest.json")).expect("json");
        assert_eq!((&v["id"], &v["bots"][0]["botId"]), (&json!(t.own.app), &json!(t.own.app)));
        assert_eq!(v["bots"].as_array().map(Vec::len), Some(1));
        assert_eq!(v["bots"][0]["scopes"], json!(["personal"]));
        assert_eq!(v["bots"][0]["supportsFiles"], true);
        for right in ["permissions", "authorization", "webApplicationInfo", "validDomains", "staticTabs", "composeExtensions"] {
            assert!(v.get(right).is_none(), "{right}");
        }
        // the schema's limits
        assert!(v["description"]["short"].as_str().is_some_and(|s| s.len() <= 80));
    }

    #[test]
    fn only_a_trial_package_offers_file_downloads() {
        let p = package("Parcels", "https://example.org");
        let bytes = manifest(&p, &teams()).unwrap_or_else(|e| panic!("{}", e.text));
        let v: Value = serde_json::from_slice(&bytes).expect("manifest");
        assert_eq!(v["bots"][0]["supportsFiles"], false);
    }

    #[test]
    fn what_teams_would_refuse_is_refused_here() {
        for (name, website, what) in [
            ("", "https://example.org", "--name"), (&"x".repeat(31), "https://example.org", "--name"),
            ("Parcels", "http://example.org", "--website"), ("Parcels", "https://", "--website"), ("Parcels", "https://?", "--website"),
        ] {
            let e = manifest(&package(name, website), &teams()).expect_err(what);
            assert!(e.text.starts_with(what), "{}", e.text);
        }
    }
}
