//! Google's Android SDK repository index: which system image to download, its
//! SHA-1, and the licence that governs it.
//!
//! The index is XML with no schema we can rely on beyond a few elements, so this is a
//! small scanner, not a parser; an unreadable layout is an error naming what is missing.

use super::API_LEVEL;
use crate::host::Arch;
use anyhow::{Context, Result, bail};

/// A system image package of the repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Package {
    /// `system-images;android-36.1;google_apis;arm64-v8a`
    pub path: String,
    pub abi: String,
    pub revision: u32,
    pub size: u64,
    /// The only checksum the repository publishes.
    pub sha1: String,
    /// The archive's file name, relative to the index's directory.
    pub url: String,
    /// Id of the licence to accept before downloading.
    pub license: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct License {
    pub id: String,
    pub text: String,
}

/// The SDK's name for the guest architecture.
pub fn abi(arch: Arch) -> &'static str {
    match arch {
        Arch::X86_64 => "x86_64",
        Arch::Aarch64 => "arm64-v8a",
    }
}

/// The repository path of the image for `arch`.
pub fn package_path(arch: Arch) -> String {
    format!(
        "system-images;android-{API_LEVEL};google_apis;{}",
        abi(arch)
    )
}

/// The text between `<name ...>` and `</name>`, from the first such element.
fn element<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}");
    let mut from = 0;
    while let Some(i) = xml[from..].find(&open) {
        let start = from + i;
        let after = start + open.len();
        // `<tag` must be the whole name: `<tag>` or `<tag attr=...>`, not `<tags>`.
        match xml.as_bytes().get(after) {
            Some(b'>' | b' ' | b'\n' | b'\t' | b'/') => {
                let body_start = after + xml[after..].find('>')? + 1;
                if xml[..body_start].ends_with("/>") {
                    return Some("");
                }
                let close = format!("</{name}>");
                let end = body_start + xml[body_start..].find(&close)?;
                return Some(&xml[body_start..end]);
            }
            _ => from = after,
        }
    }
    None
}

/// The value of attribute `attr` in the first `<name ...>` start tag.
fn attribute<'a>(xml: &'a str, name: &str, attr: &str) -> Option<&'a str> {
    let open = format!("<{name} ");
    let start = xml.find(&open)? + open.len();
    let tag = &xml[start..start + xml[start..].find('>')?];
    let key = format!("{attr}=\"");
    let v = tag.find(&key)? + key.len();
    Some(&tag[v..v + tag[v..].find('"')?])
}

/// Every `<remotePackage ...>...</remotePackage>` block.
fn packages(xml: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(i) = rest.find("<remotePackage ") {
        let Some(len) = rest[i..].find("</remotePackage>") else {
            break;
        };
        let end = i + len + "</remotePackage>".len();
        out.push(&rest[i..end]);
        rest = &rest[end..];
    }
    out
}

/// Undo the five XML entities and numeric references.
pub fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(semi) = rest.find(';').filter(|&n| n <= 10) else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let entity = &rest[1..semi];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            e if e.starts_with("#x") => u32::from_str_radix(&e[2..], 16)
                .ok()
                .and_then(char::from_u32),
            e if e.starts_with('#') => e[1..].parse().ok().and_then(char::from_u32),
            _ => None,
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &rest[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The `google_apis` image of the pinned API level for `arch`, and its licence.
/// If the repository lists several revisions, the newest.
pub fn find_package(xml: &str, arch: Arch) -> Result<(Package, License)> {
    let want = package_path(arch);
    let mut best: Option<Package> = None;
    for block in packages(xml) {
        if attribute(block, "remotePackage", "path") != Some(want.as_str()) {
            continue;
        }
        let revision: u32 = element(block, "revision")
            .and_then(|r| element(r, "major"))
            .and_then(|m| m.trim().parse().ok())
            .with_context(|| format!("{want}: no revision in the repository index"))?;
        let complete = element(block, "complete")
            .with_context(|| format!("{want}: no complete archive in the repository index"))?;
        let size: u64 = element(complete, "size")
            .and_then(|s| s.trim().parse().ok())
            .with_context(|| format!("{want}: no archive size"))?;
        let sha1 = element(complete, "checksum")
            .map(|c| c.trim().to_ascii_lowercase())
            .filter(|c| c.len() == 40 && c.bytes().all(|b| b.is_ascii_hexdigit()))
            .with_context(|| format!("{want}: no SHA-1 checksum"))?;
        if attribute(complete, "checksum", "type") != Some("sha1") {
            bail!("{want}: the repository's checksum is not a SHA-1; vmmbox needs updating");
        }
        let url = element(complete, "url")
            .map(|u| u.trim().to_string())
            .filter(|u| !u.is_empty() && !u.contains('/') && !u.contains('\\'))
            .with_context(|| format!("{want}: no usable archive name"))?;
        let license = attribute(block, "uses-license", "ref")
            .with_context(|| format!("{want}: no licence reference"))?
            .to_string();
        let package = Package {
            path: want.clone(),
            abi: abi(arch).to_string(),
            revision,
            size,
            sha1,
            url,
            license,
        };
        if best.as_ref().is_none_or(|b| revision > b.revision) {
            best = Some(package);
        }
    }
    let package = best.with_context(|| {
        format!(
            "{want} is not in Google's repository index (is Android {API_LEVEL} still published?)"
        )
    })?;
    let license = find_license(xml, &package.license)?;
    Ok((package, license))
}

/// The licence with `id`, as the repository publishes it.
pub fn find_license(xml: &str, id: &str) -> Result<License> {
    let open = format!("<license id=\"{id}\"");
    let mut from = 0;
    while let Some(i) = xml[from..].find(&open) {
        let start = from + i;
        let body = xml[start..].find('>').map(|n| start + n + 1);
        let Some(body) = body else { break };
        if let Some(end) = xml[body..].find("</license>") {
            // A `<license id=".." type="text">` definition has text; the
            // `<uses-license ref>` elements are matched by a different prefix.
            let text = unescape(xml[body..body + end].trim());
            if !text.is_empty() {
                return Ok(License {
                    id: id.to_string(),
                    text,
                });
            }
        }
        from = body;
    }
    bail!("the repository index has no licence '{id}'")
}

#[cfg(test)]
pub(super) const SAMPLE: &str = r#"<?xml version='1.0' encoding='utf-8'?>
<sdk:sdk-sys-img>
<license id="android-sdk-license" type="text">Terms and Conditions

This is the &quot;Android&quot; SDK License &amp; Agreement</license>
<license id="android-sdk-arm-dbt-license" type="text">ARM terms</license>
<remotePackage path="system-images;android-36.1;google_apis;arm64-v8a">
    <type-details xsi:type="sys-img:sysImgDetailsType">
      <api-level>36.1</api-level>
      <abi>arm64-v8a</abi>
    </type-details>
    <revision>
      <major>4</major>
    </revision>
    <uses-license ref="android-sdk-arm-dbt-license"/>
    <archives>
      <archive>
        <complete>
          <size>1933985844</size>
          <checksum type="sha1">DA1C7AB56C651637CEF86736D2EF59EF2BF52549</checksum>
          <url>arm64-v8a-36.1_r04.zip</url>
        </complete>
      </archive>
    </archives>
  </remotePackage>
<remotePackage path="system-images;android-36.1;google_apis;x86_64">
    <revision><major>3</major></revision>
    <uses-license ref="android-sdk-license"/>
    <archives><archive><complete>
          <size>1960532087</size>
          <checksum type="sha1">15261872d5f0ae4b5728faefd0380d51b61a5b23</checksum>
          <url>x86_64-36.1_r03.zip</url>
    </complete></archive></archives>
</remotePackage>
<remotePackage path="system-images;android-36.1;google_apis;x86_64">
    <revision><major>4</major></revision>
    <uses-license ref="android-sdk-license"/>
    <archives><archive><complete>
          <size>1960532087</size>
          <checksum type="sha1">15261872d5f0ae4b5728faefd0380d51b61a5b23</checksum>
          <url>x86_64-36.1_r04.zip</url>
    </complete></archive></archives>
</remotePackage>
<remotePackage path="system-images;android-35;google_apis;x86_64">
    <revision><major>9</major></revision>
</remotePackage>
</sdk:sdk-sys-img>
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_arm_image_and_lowercases_its_sha1() {
        let (p, l) = find_package(SAMPLE, Arch::Aarch64).unwrap();
        assert_eq!(p.path, "system-images;android-36.1;google_apis;arm64-v8a");
        assert_eq!(p.abi, "arm64-v8a");
        assert_eq!(p.revision, 4);
        assert_eq!(p.size, 1_933_985_844);
        assert_eq!(p.sha1, "da1c7ab56c651637cef86736d2ef59ef2bf52549");
        assert_eq!(p.url, "arm64-v8a-36.1_r04.zip");
        assert_eq!(p.license, "android-sdk-arm-dbt-license");
        assert_eq!(l.id, "android-sdk-arm-dbt-license");
        assert_eq!(l.text, "ARM terms");
    }

    #[test]
    fn the_newest_revision_wins() {
        let (p, l) = find_package(SAMPLE, Arch::X86_64).unwrap();
        assert_eq!(p.revision, 4);
        assert_eq!(p.url, "x86_64-36.1_r04.zip");
        assert_eq!(l.id, "android-sdk-license");
    }

    #[test]
    fn licence_text_is_unescaped_and_trimmed() {
        let l = find_license(SAMPLE, "android-sdk-license").unwrap();
        assert!(l.text.starts_with(
            "Terms and Conditions\n\nThis is the \"Android\" SDK License & Agreement"
        ));
        assert!(l.text.ends_with("Agreement"));
    }

    #[test]
    fn unescape_handles_entities_and_stray_ampersands() {
        assert_eq!(
            unescape("a &lt;b&gt; &amp;&amp; &#65;&#x42; &apos;"),
            "a <b> && AB '"
        );
        assert_eq!(unescape("AT&T and &bogus; &"), "AT&T and &bogus; &");
    }

    #[test]
    fn a_missing_package_or_licence_is_an_error_that_says_which() {
        let none = "<sdk:sdk-sys-img></sdk:sdk-sys-img>";
        let e = find_package(none, Arch::X86_64).unwrap_err().to_string();
        assert!(
            e.contains("system-images;android-36.1;google_apis;x86_64"),
            "{e}"
        );
        let e = find_license(SAMPLE, "no-such-licence")
            .unwrap_err()
            .to_string();
        assert!(e.contains("no-such-licence"), "{e}");
    }

    #[test]
    fn a_bad_checksum_or_archive_name_is_refused() {
        let bad_sum = SAMPLE.replace("DA1C7AB56C651637CEF86736D2EF59EF2BF52549", "nothex");
        assert!(find_package(&bad_sum, Arch::Aarch64).is_err());
        let bad_url = SAMPLE.replace("arm64-v8a-36.1_r04.zip", "../evil.zip");
        assert!(find_package(&bad_url, Arch::Aarch64).is_err());
        let sha256 = SAMPLE.replace("type=\"sha1\">DA1C", "type=\"sha256\">DA1C");
        assert!(find_package(&sha256, Arch::Aarch64).is_err());
    }

    #[test]
    fn element_does_not_match_a_longer_tag_name() {
        assert_eq!(element("<tags>no</tags><tag>yes</tag>", "tag"), Some("yes"));
        assert_eq!(element("<a x=\"1\">body</a>", "a"), Some("body"));
        assert_eq!(attribute("<a x=\"1\" y=\"2\">", "a", "y"), Some("2"));
    }
}
