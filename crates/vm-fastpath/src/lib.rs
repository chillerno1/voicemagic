//! Zero-screenshot exact-phrase fast-path matcher and pointing-prompt classifier.

pub mod matcher;
pub mod pointing;

pub use matcher::{FastPathMatch, FastPathMatcher};
pub use pointing::is_pointing_prompt;

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::time::{Duration, Instant};
    use vm_protocol::{
        ActionStep, ExecutionMode, REPEAT_WINDOW_MS, WindowOperation, validate_batch_with_apps,
    };

    #[test]
    fn custom_shortcuts_take_precedence_and_extra_apps_match() {
        let mut shortcuts = BTreeMap::new();
        shortcuts.insert(
            "open notes".to_string(),
            vec![ActionStep::Open {
                target: "custom-notes".to_string(),
            }],
        );
        shortcuts.insert(
            "deploy staging".to_string(),
            vec![
                ActionStep::Workspace {
                    target: "3".to_string(),
                },
                ActionStep::Press {
                    keys: "ctrl+l".to_string(),
                },
            ],
        );

        let mut extra_apps = BTreeMap::new();
        extra_apps.insert("custom-notes".to_string(), vec!["notes-bin".to_string()]);
        extra_apps.insert("obsidian".to_string(), vec!["obsidian".to_string()]);

        let mut matcher = FastPathMatcher::new(shortcuts, extra_apps.clone());

        // Custom shortcut overrides built-in "open notes" even with polite filler.
        let m1 = matcher.match_command("Please open notes!").unwrap();
        assert_eq!(
            m1.steps,
            vec![ActionStep::Open {
                target: "custom-notes".to_string()
            }]
        );
        assert!(validate_batch_with_apps(&m1.steps, ExecutionMode::Drive, false, &extra_apps).is_ok());

        // Multi-step custom shortcut.
        let m2 = matcher.match_command("Hey, deploy staging, please.").unwrap();
        assert_eq!(m2.steps.len(), 2);
        assert!(validate_batch_with_apps(&m2.steps, ExecutionMode::Drive, false, &extra_apps).is_ok());

        // Extra app via built-in `open <target>`.
        let m3 = matcher.match_command("open obsidian").unwrap();
        assert_eq!(
            m3.steps,
            vec![ActionStep::Open {
                target: "obsidian".to_string()
            }]
        );
        assert!(validate_batch_with_apps(&m3.steps, ExecutionMode::Drive, false, &extra_apps).is_ok());
    }

    #[test]
    fn multi_clause_prompts_are_strictly_rejected() {
        let mut matcher = FastPathMatcher::default();
        let multi_clause = [
            "open browser and search cats",
            "open terminal then run tests",
            "scroll down and click submit",
            "workspace 2 and open browser",
            "copy and paste",
            "click the save button",
            "close window and open files",
            "press enter and type hello",
            "open unknown-app",
        ];

        for prompt in multi_clause {
            assert!(
                matcher.match_command(prompt).is_none(),
                "multi-clause or unknown prompt should return None: {prompt}"
            );
        }
    }

    #[test]
    fn literal_prefixes_preserve_casing_and_punctuation() {
        let mut matcher = FastPathMatcher::default();
        let t = matcher.match_command("Please type Hello, World!").unwrap();
        assert_eq!(
            t.steps,
            vec![ActionStep::Type {
                text: "Hello, World!".to_string()
            }]
        );

        let l = matcher.match_command("label Save Button").unwrap();
        assert_eq!(
            l.steps,
            vec![ActionStep::Label {
                text: "Save Button".to_string(),
                x: 500.0,
                y: 500.0,
            }]
        );

        assert!(matcher.match_command("type").is_none());
        assert!(matcher.match_command("label   ").is_none());
    }

    #[test]
    fn builtin_workspaces_windows_apps_scroll_pointer_and_shortcuts_validate() {
        let mut matcher = FastPathMatcher::default();
        let empty_apps = BTreeMap::new();

        let cases: &[(&str, ActionStep)] = &[
            (
                "workspace 1",
                ActionStep::Workspace {
                    target: "1".into(),
                },
            ),
            (
                "workspace ten",
                ActionStep::Workspace {
                    target: "10".into(),
                },
            ),
            (
                "switch to pane 1",
                ActionStep::Workspace {
                    target: "1".into(),
                },
            ),
            (
                "go to desktop 3",
                ActionStep::Workspace {
                    target: "3".into(),
                },
            ),
            (
                "space four",
                ActionStep::Workspace {
                    target: "4".into(),
                },
            ),
            (
                "next pane",
                ActionStep::Workspace {
                    target: "next".into(),
                },
            ),
            (
                "previous desktop",
                ActionStep::Workspace {
                    target: "prev".into(),
                },
            ),
            (
                "next workspace",
                ActionStep::Workspace {
                    target: "next".into(),
                },
            ),
            (
                "prev workspace",
                ActionStep::Workspace {
                    target: "prev".into(),
                },
            ),
            (
                "fullscreen",
                ActionStep::WindowOp {
                    op: WindowOperation::Fullscreen,
                },
            ),
            (
                "toggle float",
                ActionStep::WindowOp {
                    op: WindowOperation::ToggleFloat,
                },
            ),
            (
                "close window",
                ActionStep::WindowOp {
                    op: WindowOperation::Close,
                },
            ),
            (
                "last window",
                ActionStep::WindowOp {
                    op: WindowOperation::FocusLast,
                },
            ),
            (
                "open browser",
                ActionStep::Open {
                    target: "browser".into(),
                },
            ),
            (
                "open downloads",
                ActionStep::Open {
                    target: "downloads".into(),
                },
            ),
            ("scroll up", ActionStep::Scroll { dy: 360, dx: 0 }),
            ("scroll down a little", ActionStep::Scroll { dy: -120, dx: 0 }),
            ("scroll down a bit", ActionStep::Scroll { dy: -120, dx: 0 }),
            ("scroll down more", ActionStep::Scroll { dy: -600, dx: 0 }),
            ("scroll left a lot", ActionStep::Scroll { dy: 0, dx: -960 }),
            ("scroll right 480", ActionStep::Scroll { dy: 0, dx: 480 }),
            ("click", ActionStep::Click { x: None, y: None }),
            (
                "double click",
                ActionStep::DoubleClick { x: None, y: None },
            ),
            ("right click", ActionStep::RightClick { x: None, y: None }),
            (
                "copy",
                ActionStep::Press {
                    keys: "ctrl+c".into(),
                },
            ),
            (
                "paste",
                ActionStep::Press {
                    keys: "ctrl+v".into(),
                },
            ),
            (
                "undo",
                ActionStep::Press {
                    keys: "ctrl+z".into(),
                },
            ),
            (
                "redo",
                ActionStep::Press {
                    keys: "ctrl+shift+z".into(),
                },
            ),
            (
                "save",
                ActionStep::Press {
                    keys: "ctrl+s".into(),
                },
            ),
            (
                "find",
                ActionStep::Press {
                    keys: "ctrl+f".into(),
                },
            ),
            (
                "new tab",
                ActionStep::Press {
                    keys: "ctrl+t".into(),
                },
            ),
            (
                "close tab",
                ActionStep::Press {
                    keys: "ctrl+w".into(),
                },
            ),
            (
                "next tab",
                ActionStep::Press {
                    keys: "ctrl+tab".into(),
                },
            ),
            (
                "prev tab",
                ActionStep::Press {
                    keys: "ctrl+shift+tab".into(),
                },
            ),
            (
                "reload",
                ActionStep::Press {
                    keys: "ctrl+r".into(),
                },
            ),
            (
                "zoom in",
                ActionStep::Press {
                    keys: "ctrl+plus".into(),
                },
            ),
            (
                "zoom out",
                ActionStep::Press {
                    keys: "ctrl+minus".into(),
                },
            ),
            (
                "zoom reset",
                ActionStep::Press {
                    keys: "ctrl+0".into(),
                },
            ),
            (
                "go back",
                ActionStep::Press {
                    keys: "alt+left".into(),
                },
            ),
            (
                "go forward",
                ActionStep::Press {
                    keys: "alt+right".into(),
                },
            ),
            (
                "screenshot",
                ActionStep::Press {
                    keys: "Print".into(),
                },
            ),
            (
                "press ctrl+shift+t",
                ActionStep::Press {
                    keys: "ctrl+shift+t".into(),
                },
            ),
            (
                "press ctrl l",
                ActionStep::Press {
                    keys: "ctrl+l".into(),
                },
            ),
            (
                "enter",
                ActionStep::Press {
                    keys: "Return".into(),
                },
            ),
            (
                "escape",
                ActionStep::Press {
                    keys: "Escape".into(),
                },
            ),
            (
                "tab",
                ActionStep::Press {
                    keys: "Tab".into(),
                },
            ),
            (
                "page up",
                ActionStep::Press {
                    keys: "Prior".into(),
                },
            ),
            (
                "page down",
                ActionStep::Press {
                    keys: "Next".into(),
                },
            ),
            (
                "up arrow",
                ActionStep::Press { keys: "Up".into() },
            ),
            (
                "down arrow",
                ActionStep::Press {
                    keys: "Down".into(),
                },
            ),
            (
                "left arrow",
                ActionStep::Press {
                    keys: "Left".into(),
                },
            ),
            (
                "right arrow",
                ActionStep::Press {
                    keys: "Right".into(),
                },
            ),
        ];

        for (phrase, expected) in cases {
            let matched = matcher
                .match_command(phrase)
                .unwrap_or_else(|| panic!("expected fastpath match for '{phrase}'"));
            assert_eq!(matched.steps, vec![expected.clone()], "for phrase '{phrase}'");
            assert!(
                validate_batch_with_apps(&matched.steps, ExecutionMode::Drive, false, &empty_apps)
                    .is_ok(),
                "invalid batch emitted for '{phrase}'"
            );
        }

        // Out-of-bounds scroll delta is rejected cleanly.
        assert!(matcher.match_command("scroll down 99999").is_none());
        assert!(matcher.match_command("scroll down 0").is_none());
    }

    #[test]
    fn repeat_memory_respects_15s_window() {
        let mut matcher = FastPathMatcher::default();
        let t0 = Instant::now();

        // Nothing recorded yet.
        assert!(matcher.match_command_at("again", t0).is_none());

        let first = matcher.match_command_at("scroll down", t0).unwrap();
        assert_eq!(first.steps, vec![ActionStep::Scroll { dy: -360, dx: 0 }]);

        // Within 15 s: repeats cleanly for all repeat phrases.
        let r1 = matcher
            .match_command_at("a little more", t0 + Duration::from_secs(5))
            .unwrap();
        assert_eq!(r1.steps, first.steps);

        let r2 = matcher
            .match_command_at("a bit more", t0 + Duration::from_secs(12))
            .unwrap();
        assert_eq!(r2.steps, first.steps);

        // Repeat refreshed the timestamp to t0+12s; 10s later (t0+22s) is still within 15s of t0+12s.
        let r3 = matcher
            .match_command_at("again", t0 + Duration::from_secs(22))
            .unwrap();
        assert_eq!(r3.steps, first.steps);

        // Beyond 15 s after t0+22s: expires and returns None.
        let expired_at = t0 + Duration::from_secs(22) + Duration::from_millis(REPEAT_WINDOW_MS + 1);
        assert!(matcher.match_command_at("again", expired_at).is_none());
    }

    #[test]
    fn is_pointing_prompt_detects_all_pointing_phrases() {
        assert!(is_pointing_prompt("point to save"));
        assert!(is_pointing_prompt("Point at the close button"));
        assert!(is_pointing_prompt("Please highlight the search bar."));
        assert!(is_pointing_prompt("Where is the settings icon?"));
        assert!(is_pointing_prompt("Can you show me the terminal tab?"));

        assert!(!is_pointing_prompt("click the save button"));
        assert!(!is_pointing_prompt("open browser"));
        assert!(!is_pointing_prompt("point to"));
        assert!(!is_pointing_prompt(""));
    }

    #[test]
    fn from_config_polite_wrappers_and_invalid_chords() {
        let mut cfg = vm_protocol::Config::default();
        cfg.apps
            .insert("musicbox".to_string(), vec!["musicbox".to_string()]);
        cfg.shortcuts.insert(
            "focus mail".to_string(),
            vec![ActionStep::Open {
                target: "mail".to_string(),
            }],
        );
        let mut matcher = FastPathMatcher::from_config(&cfg);

        assert_eq!(
            matcher
                .match_command("Can you please open musicbox?")
                .unwrap()
                .steps,
            vec![ActionStep::Open {
                target: "musicbox".to_string()
            }]
        );
        assert_eq!(
            matcher.match_command("Okay, focus mail, please!").unwrap().steps,
            vec![ActionStep::Open {
                target: "mail".to_string()
            }]
        );

        // Invalid spoken chords rejected cleanly.
        assert!(matcher.match_command("press the blue button").is_none());
        assert!(matcher.match_command("press ctrl+ctrl+c").is_none());
        assert!(matcher.match_command("press ctrl+alt+shift+super+ctrl+a").is_none());
    }
}
