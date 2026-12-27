// SPDX-License-Identifier: Apache-2.0
//! The AppStream catalogs: which application an executable belongs to.
//!
//! The catalogs are fixtures taken from the catalogs a Fedora desktop ships,
//! with three components kept word for word: a Fedora desktop application
//! with a `provides/binary`, a codec component that has none (and carries
//! its `metadata_license`), and a Flatpak application with a `bundle` ref.
//! Everything written — the compressed catalog, the limits below what a real
//! catalog needs — lives in a directory below `/tmp` that the test creates
//! and removes again. Nothing here needs AppStream to be installed on the
//! machine the tests run on; the one test that does is ignored.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use flate2::Compression;
use flate2::write::GzEncoder;
use wident_providers::appstream::{AppStreamIndex, Limits};
use wident_providers::fs::ReadMeter;

/// The fixtures, as they are in the repository.
fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/appstream")
}

/// A directory below `/tmp` that exists for one test and is removed when the
/// guard is dropped, also when the test fails.
struct Scratch(PathBuf);

impl Scratch {
    fn new(label: &str) -> Self {
        let path = PathBuf::from(format!("/tmp/wident-providers-appstream-{}-{label}", std::process::id()));
        match fs::remove_dir_all(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("leftover scratch directory cannot be removed: {error}"),
        }
        fs::create_dir_all(&path).expect("the scratch directory is created");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn open(dirs: &[PathBuf]) -> AppStreamIndex {
    AppStreamIndex::open(dirs, Arc::new(ReadMeter::new()))
}

fn gzip(text: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(text).expect("the encoder takes the text");
    encoder.finish().expect("the encoder finishes")
}

/// The three components of the fixture are read: the application names its
/// executable, and the codec, which names no desktop entry, names none.
#[test]
fn a_catalog_names_the_application_of_an_executable() {
    let index = open(&[fixtures()]);
    let application = index
        .application_of("algobox")
        .expect("the fixture names the executable of its application");
    assert_eq!(application.desktop_id, "algobox");
    assert_eq!(application.categories, ["Education", "Math", "Qt", "Science"]);
    assert_eq!(
        index.application_of("Tonbrett"),
        Some(&wident_providers::appstream::Application {
            desktop_id: "dev.schlaubi.Tonbrett".to_owned(),
            categories: vec!["Audio".to_owned()],
        })
    );
    // A path is not a file name, and a component without a launchable names
    // no executable at all.
    assert_eq!(index.application_of("/usr/bin/algobox"), None);
    assert_eq!(index.application_of("gstreamer-libav"), None);
    assert!(index.problems().is_empty(), "{:?}", index.problems());
    assert_eq!(index.components(), 3);
    assert_eq!(index.catalogs(), [fixtures().join("catalog.xml")]);
}

/// A Flatpak application is known by its application id, which is the id in
/// its `bundle` ref and not the id of the component.
#[test]
fn a_flatpak_application_is_known_by_the_id_of_its_bundle() {
    let index = open(&[fixtures()]);
    assert_eq!(
        index.flatpak_categories("dev.schlaubi.Tonbrett").map(<[String]>::to_vec),
        Some(vec!["Audio".to_owned()])
    );
    // The Fedora application has no Flatpak bundle.
    assert_eq!(index.flatpak_categories("algobox"), None);
    assert_eq!(index.flatpak_categories("app/dev.schlaubi.Tonbrett/x86_64/stable"), None);
}

/// A catalog that does not parse is reported and skipped; the catalogs
/// beside it are still read.
#[test]
fn a_broken_catalog_is_reported_and_skipped() {
    let index = open(&[fixtures().join("broken")]);
    let problems = index.problems();
    assert_eq!(problems.len(), 2, "{problems:?}");
    assert!(problems[0].path.ends_with("broken.xml"), "{problems:?}");
    assert!(problems[0].problem.contains("ends inside an element"), "{problems:?}");
    assert!(problems[1].path.ends_with("not-a-catalog.xml"), "{problems:?}");
    assert!(problems[1].problem.contains("components element"), "{problems:?}");
    assert!(problems.iter().all(|fault| fault.to_string().contains(fault.problem.as_str())));
    // A catalog that is well formed and says nothing is no problem at all.
    assert!(index.catalogs().iter().any(|path| path.ends_with("empty.xml")), "{:?}", index.catalogs());
    assert_eq!(index.components(), 0);
}

/// A directory that does not exist is not a fault: a machine without
/// AppStream has an empty index and the directories it looked in.
#[test]
fn a_missing_directory_is_an_empty_index() {
    let index = open(&[PathBuf::from("/nonexistent/appstream")]);
    assert_eq!(index.components(), 0);
    assert_eq!(index.application_of("algobox"), None);
    assert!(index.problems().is_empty(), "{:?}", index.problems());
    assert_eq!(index.directories()[0], PathBuf::from("/nonexistent/appstream"));
    assert!(index.directories().len() > 1, "the Flatpak directories are searched as well");
}

/// The bounds are the documented ones and cut what is past them.
#[test]
fn the_limits_cut_a_catalog_short() {
    let limits = Limits {
        binaries: 0,
        ..Limits::default()
    };
    let index = AppStreamIndex::open_with(&[fixtures()], Arc::new(ReadMeter::new()), limits);
    assert_eq!(index.components(), 3, "the components are still read");
    assert_eq!(index.application_of("algobox"), None, "no component may name an executable");

    let limits = Limits {
        file: 1024,
        ..Limits::default()
    };
    let index = AppStreamIndex::open_with(&[fixtures()], Arc::new(ReadMeter::new()), limits);
    assert_eq!(index.application_of("algobox"), None);
    assert!(
        index
            .problems()
            .iter()
            .any(|fault| fault.path.ends_with("catalog.xml") && fault.problem.contains("1024-byte limit")),
        "{:?}",
        index.problems()
    );
}

/// A compressed catalog is decompressed before it is parsed, and a catalog
/// that expands past the bound is dropped rather than half-read.
#[test]
fn a_gzipped_catalog_is_read_and_bounded() {
    let scratch = Scratch::new("gzip");
    let text = fs::read(fixtures().join("catalog.xml")).expect("the fixture");
    fs::write(scratch.path().join("appstream.xml.gz"), gzip(&text)).expect("the compressed catalog");
    let index = open(&[scratch.path().to_owned()]);
    assert!(index.problems().is_empty(), "{:?}", index.problems());
    assert_eq!(index.application_of("algobox").map(|application| &*application.desktop_id), Some("algobox"));

    let limits = Limits {
        decompressed: text.len() - 1,
        ..Limits::default()
    };
    let index = AppStreamIndex::open_with(&[scratch.path().to_owned()], Arc::new(ReadMeter::new()), limits);
    assert_eq!(index.components(), 0);
    assert_eq!(index.problems().len(), 1, "{:?}", index.problems());
    assert!(index.problems()[0].problem.contains("expands to more than"), "{:?}", index.problems());
}

/// A well-formed catalog naming one executable.
fn catalog(desktop_id: &str, binary: &str) -> Vec<u8> {
    format!(
        "<components version=\"0.8\"><component>\
         <launchable type=\"desktop-id\">{desktop_id}.desktop</launchable>\
         <provides><binary>{binary}</binary></provides>\
         </component></components>\n"
    )
    .into_bytes()
}

/// A compressed catalog that expands past the bound is dropped whole: the
/// entries it had already contributed are taken back out, and the catalog
/// beside it is still read.
#[test]
fn a_compressed_catalog_that_expands_past_the_bound_is_dropped_whole() {
    let scratch = Scratch::new("expands");
    let mut text = catalog("gone", "gone-binary");
    text.extend_from_slice(b"<!--");
    text.resize(text.len() + 64 * 1024, b'x');
    text.extend_from_slice(b"-->");
    fs::write(scratch.path().join("appstream.xml.gz"), gzip(&text)).expect("the compressed catalog");
    fs::write(scratch.path().join("z-kept.xml"), catalog("kept", "kept-binary")).expect("a catalog beside it");

    // The bound is crossed after the component at the front of the document
    // has been merged, so the catalog is half-known when it is dropped.
    let limits = Limits {
        decompressed: 20 * 1024,
        ..Limits::default()
    };
    let index = AppStreamIndex::open_with(&[scratch.path().to_owned()], Arc::new(ReadMeter::new()), limits);
    assert_eq!(index.components(), 1, "only the catalog beside it is read");
    assert_eq!(
        index.application_of("gone-binary"),
        None,
        "what the dropped catalog contributed is taken back out"
    );
    assert_eq!(index.application_of("kept-binary").map(|application| &*application.desktop_id), Some("kept"));
    let problems = index.problems();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].path.ends_with("appstream.xml.gz"), "{problems:?}");
    assert!(problems[0].problem.contains("expands to more than"), "{problems:?}");
}

/// Compressed data that is corrupt is reported and skipped, and the catalog
/// beside it is still read.
#[test]
fn corrupt_compressed_data_is_reported_and_skipped() {
    let scratch = Scratch::new("corrupt");
    fs::write(
        scratch.path().join("appstream.xml.gz"),
        b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x00\x03 not a deflate stream",
    )
    .expect("the corrupt catalog");
    fs::write(scratch.path().join("z-kept.xml"), catalog("kept", "kept-binary")).expect("a catalog beside it");

    let index = open(&[scratch.path().to_owned()]);
    assert_eq!(index.components(), 1, "only the catalog beside it is read");
    assert_eq!(index.application_of("kept-binary").map(|application| &*application.desktop_id), Some("kept"));
    let problems = index.problems();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].path.ends_with("appstream.xml.gz"), "{problems:?}");
    assert!(problems[0].problem.contains("cannot be read"), "{problems:?}");
}

/// Only regular files are opened: a symbolic link and a directory are
/// reported and left alone.
#[test]
fn a_symbolic_link_and_a_directory_are_not_read() {
    let scratch = Scratch::new("kinds");
    std::os::unix::fs::symlink(fixtures().join("catalog.xml"), scratch.path().join("linked.xml"))
        .expect("the link is made");
    fs::create_dir(scratch.path().join("directory.xml")).expect("the directory is made");
    fs::write(scratch.path().join("plain.xml"), "<components version=\"0.8\"/>\n").expect("an empty catalog");
    let index = open(&[scratch.path().to_owned()]);
    assert_eq!(index.components(), 0);
    let problems: Vec<&str> = index.problems().iter().map(|fault| fault.problem.as_str()).collect();
    assert_eq!(problems.len(), 2, "{problems:?}");
    assert!(problems.iter().any(|problem| problem.contains("symbolic link")), "{problems:?}");
    assert!(problems.iter().any(|problem| problem.contains("not a regular file")), "{problems:?}");
    assert!(index.application_of("algobox").is_none());
    // The empty catalog itself is well formed and says nothing.
    assert_eq!(index.catalogs().len(), 1, "{:?}", index.catalogs());
}

/// The catalogs of the machine the tests run on are read, when it has any.
#[test]
#[ignore = "needs the AppStream catalogs of a distribution: /usr/share/swcatalog/xml"]
fn the_host_catalogs_are_read() {
    let dirs: Vec<PathBuf> = ["/usr/share/swcatalog/xml", "/usr/share/app-info/xmls"]
        .iter()
        .map(PathBuf::from)
        .collect();
    let index = open(&dirs);
    assert!(index.components() > 0, "the host has components to read");
    let application = index
        .application_of("nautilus")
        .expect("the host names the file manager");
    assert_eq!(application.desktop_id, "org.gnome.Nautilus");
    assert!(application.categories.iter().any(|category| category == "FileManager"), "{application:?}");
    assert_eq!(index.application_of("/usr/bin/nautilus"), None);
    assert!(index.flatpak_categories("org.mozilla.firefox").is_some(), "the Flatpak catalog is read");
}
