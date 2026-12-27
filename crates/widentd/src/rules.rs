// SPDX-License-Identifier: Apache-2.0
//! Reading the rule packs the daemon runs with.
//!
//! The packs come from the system directories in the order the options give
//! them, then from the rules directory of every user who has a session now.
//! A pack of a user's directory applies to that user's subjects only: the
//! scope travels with the pack into the rule set, which drops a scoped rule
//! for any subject that is not `user-<uid>/…`. A user's directory that was
//! never made holds no rules; that is not an error.
//!
//! Reloading reads the same two sources again, so a user who logged in
//! since the daemon started is picked up by a reload. A reload is asked for
//! when the sessions change and when a user's rules directory changes; the
//! directories are watched by [`crate::watch`] and the reading happens on the
//! worker thread.

use std::path::PathBuf;

use wident_model::RejectedPack;
use wident_rules::RuleSet;

use crate::{
    log::{self, Level},
    options,
};

/// The rule set in effect: the packs of `system_dirs`, then those of every
/// user with a session, together with the packs that were refused.
///
/// A session list that cannot be read leaves the system packs in force and
/// is reported: the daemon keeps identifying, but no user's rules are loaded
/// while their sessions cannot be enumerated.
pub(crate) fn load(system_dirs: &[PathBuf]) -> (RuleSet, Vec<RejectedPack>) {
    RuleSet::load_scoped(system_dirs, &session_users())
}

/// Every user who has a session now, with that user's rules directory. A
/// session list that cannot be read is reported and stands for nobody: the
/// system packs stay in force, and the sessions are listed again when they
/// change.
pub(crate) fn session_users() -> Vec<(u32, PathBuf)> {
    match options::session_user_rule_dirs() {
        Ok(users) => users,
        Err(error) => {
            log::log(Level::Warning, format_args!("no user's rule packs are read: {error}"));
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};

    use wident_model::{key, RejectedPack};
    use wident_rules::{RuleSet, View};

    /// A private directory that removes itself.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "widentd-rules-test-{}-{tag}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).expect("scratch directory is created");
            Self(dir)
        }

        fn dir(&self) -> &Path {
            &self.0
        }

        fn write(&self, name: &str, text: &str) -> PathBuf {
            let path = self.0.join(name);
            std::fs::write(&path, text).expect("file is written");
            path
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const SYSTEM_PACK: &str = r#"{
        "schema": 1,
        "id": "test.system",
        "apps": [
            {"id": "player", "match": {"comm": "player"}, "cpu": "interactive", "confidence": 0.7}
        ]
    }"#;

    const USER_PACK: &str = r#"{
        "schema": 1,
        "id": "test.user",
        "apps": [
            {"id": "editor", "match": {"comm": "editor"}, "cpu": "interactive", "confidence": 0.9}
        ],
        "fallbacks": [
            {"id": "heavy", "match": {"io.rate": "heavy"}, "io": "stream-read", "confidence": 0.8}
        ]
    }"#;

    /// A view of one unit of the system manager, with a name.
    fn system_subject(unit: &str, comm: &str) -> View {
        let mut view = View::new();
        view.set(key::UNIT, [unit]);
        view.set(key::CGROUP, [format!("/system.slice/{unit}")]);
        view.set("comm", [comm]);
        view
    }

    /// A view of one unit of a user's manager, with a name.
    fn user_subject(uid: u32, unit: &str, comm: &str) -> View {
        let mut view = View::new();
        view.set(key::UNIT, [unit]);
        view.set(
            key::CGROUP,
            [format!("/user.slice/user-{uid}.slice/user@{uid}.service/app.slice/{unit}")],
        );
        view.set("comm", [comm]);
        view
    }

    fn user_rules() -> (RuleSet, Vec<RejectedPack>) {
        let system = Scratch::new("system");
        system.write("10-system.json", SYSTEM_PACK);
        let user = Scratch::new("user");
        user.write("10-user.json", USER_PACK);
        RuleSet::load_scoped(&[system.dir().to_owned()], &[(1000, user.dir().to_owned())])
    }

    #[test]
    fn a_user_pack_applies_to_that_users_subjects_only() {
        let (rules, rejected) = user_rules();
        assert!(rejected.is_empty(), "{rejected:?}");

        let own = rules.match_name(&user_subject(1000, "editor.scope", "editor"));
        assert_eq!(
            own.winner.as_ref().map(|hit| hit.reference.as_str()),
            Some("test.user/editor"),
            "the user's own name rule matches"
        );

        for view in [system_subject("editor.service", "editor"), user_subject(1001, "editor.scope", "editor")] {
            let other = rules.match_name(&view);
            assert_eq!(other.winner, None, "only the user 1000 pack names an editor: {view:?}");
        }

        let system = rules.match_name(&system_subject("player.service", "player"));
        assert_eq!(system.winner.as_ref().map(|hit| hit.reference.as_str()), Some("test.system/player"));
    }

    #[test]
    fn a_user_pack_reaches_the_behaviour_layer_for_that_user_only() {
        let (rules, _) = user_rules();
        let mut own = user_subject(1000, "build.scope", "make");
        own.set("io.rate", ["heavy"]);
        let hits = rules.fallback_hits(&own);
        assert_eq!(hits.first().map(|hit| hit.reference.as_str()), Some("test.user/heavy"), "{hits:?}");

        let mut other = system_subject("build.service", "make");
        other.set("io.rate", ["heavy"]);
        let hits = rules.fallback_hits(&other);
        assert!(
            hits.iter().all(|hit| hit.reference != "test.user/heavy"),
            "a system subject is not matched by a user's rule: {hits:?}"
        );
    }

    #[test]
    fn an_invalid_user_pack_is_refused_and_the_system_packs_still_load() {
        let system = Scratch::new("system-invalid");
        system.write("10-system.json", SYSTEM_PACK);
        let user = Scratch::new("user-invalid");
        user.write("10-broken.json", r#"{"schema": 1, "id": "test.broken", "apps": [{"id": "#);
        user.write(
            "20-thresholds.json",
            r#"{"schema": 1, "id": "test.thresholds", "thresholds": {"cpu_idle_cores": 0.5}}"#,
        );
        user.write(
            "30-replace.json",
            r#"{"schema": 1, "id": "test.system", "apps": []}"#,
        );

        let (rules, rejected) = RuleSet::load_scoped(&[system.dir().to_owned()], &[(1000, user.dir().to_owned())]);
        let reasons: BTreeMap<&str, &str> = rejected
            .iter()
            .map(|pack| (pack.pack.as_str(), pack.reason.as_str()))
            .collect();
        assert!(reasons.contains_key("<unparsed>"), "{rejected:?}");
        assert!(
            reasons["test.thresholds"].contains("cannot set thresholds"),
            "{rejected:?}"
        );
        assert!(
            reasons["test.system"].contains("cannot replace the pack"),
            "a user's pack cannot take the place of a system pack: {rejected:?}"
        );

        let system = rules.match_name(&system_subject("player.service", "player"));
        assert_eq!(
            system.winner.as_ref().map(|hit| hit.reference.as_str()),
            Some("test.system/player"),
            "the system pack is in force"
        );
        let ids: Vec<&str> = rules.packs().iter().map(|pack| pack.id.as_str()).collect();
        assert_eq!(ids, ["io.kleinia.core", "test.system"], "{ids:?}");
    }

    #[test]
    fn the_declared_scenarios_name_the_pack_that_declared_them() {
        let system = Scratch::new("system-scenarios");
        system.write(
            "10-system.json",
            r#"{"schema": 1, "id": "test.system", "scenarios": [{"id": "game"}, {"id": "meeting"}]}"#,
        );
        let user = Scratch::new("user-scenarios");
        user.write(
            "10-user.json",
            r#"{"schema": 1, "id": "test.user", "scenarios": [
                {"id": "reading", "match": {"launch": "user-app"}, "confidence": 0.6}
            ]}"#,
        );
        let (rules, rejected) = RuleSet::load_scoped(&[system.dir().to_owned()], &[(1000, user.dir().to_owned())]);
        assert!(rejected.is_empty(), "{rejected:?}");
        let declarations = rules.scenario_declarations();
        assert!(declarations.contains(&("game".to_owned(), "test.system".to_owned())), "{declarations:?}");
        assert!(declarations.contains(&("meeting".to_owned(), "test.system".to_owned())), "{declarations:?}");
        assert!(declarations.contains(&("reading".to_owned(), "test.user".to_owned())), "{declarations:?}");
        for (scenario, pack) in &declarations {
            assert!(
                rules.scenarios().any(|name| name == scenario),
                "{scenario} is declared and listed"
            );
            assert!(!pack.is_empty(), "{scenario} names its pack");
        }
    }
}
