//! The `usb-storage.quirks=` kernel parameter that turns UAS off for USB
//! drives known to misbehave under it (resets, I/O errors, stalls on a Pi).
//!
//! One list ([`KNOWN_UAS_QUIRKS`]) serves both setup (which adds every entry)
//! and the server's startup check (`sentryusb_api::uas_quirk`, which adds the
//! data drive's own entry when it is on this list or fails under UAS). The
//! shell twin `KNOWN_UAS_QUIRK_DEVICES` in `setup/pi/setup-sentryusb` must
//! match it; a test checks.
//!
//! The kernel's buffer holds 127 characters, 12 per entry with the comma, so
//! at most 10 entries fit. Keep this list to drives with real evidence; the
//! runtime error trigger covers the rest, one drive at a time.
//!
//! Every in-process writer of cmdline.txt (setup and the server's check)
//! holds [`crate::env::cmdline_lock`] from its read to its write, so one
//! never writes back a copy the other changed meanwhile.

/// `vendor:product` (lowercase hex) and what the drive is.
pub const KNOWN_UAS_QUIRKS: &[(&str, &str)] = &[
    ("04e8:4001", "Samsung PSSD T7 / T7 Shield / T7 Touch"),
    ("04e8:4011", "Samsung PSSD T5 EVO"),
    ("04e8:61f5", "Samsung PSSD T5 / T3"),
    ("04e8:6200", "Samsung PSSD T5 EVO (stalls under UAS; seen on an 8TB unit)"),
    ("04e8:6201", "Samsung PSSD T5 EVO (same drive after a USB re-enumeration)"),
    ("174c:55aa", "ASMedia ASM1051E (common in USB-SATA enclosures)"),
    ("152d:0578", "JMicron JMS578 (common in USB-SATA enclosures)"),
    // Not 0781:55b0 (SanDisk Portable SSD E30, SDSSDE30-*): no report of it
    // failing under UAS. The server's error trigger adds it on a Pi where it
    // does fail.
];

/// The ids of [`KNOWN_UAS_QUIRKS`], in order.
pub fn known_uas_quirk_ids() -> Vec<&'static str> {
    KNOWN_UAS_QUIRKS.iter().map(|(id, _)| *id).collect()
}

/// Is `id` on [`KNOWN_UAS_QUIRKS`]? Case-insensitive.
pub fn is_known(id: &str) -> bool {
    KNOWN_UAS_QUIRKS.iter().any(|(k, _)| k.eq_ignore_ascii_case(id))
}

/// Does any `usb-storage.quirks=` parameter in `content` already have an
/// entry for `id`, with any flags (an entry set by hand counts)?
pub fn has_entry(content: &str, id: &str) -> bool {
    let id = id.to_ascii_lowercase();
    content
        .split_whitespace()
        .filter(|t| is_usb_storage_quirks(t))
        .flat_map(|t| t[USB_STORAGE_QUIRKS.len()..].split(','))
        .any(|e| {
            e.to_ascii_lowercase()
                .strip_prefix(id.as_str())
                .is_some_and(|rest| rest.starts_with(':'))
        })
}

/// The flags of `id`'s entry in the `usb-storage.quirks=` parameter
/// (`Some("u")` for `0781:55b0:u`, `Some("")` for an empty opt-out entry),
/// or None when there is no entry. Ids match regardless of case.
pub fn entry_flags(content: &str, id: &str) -> Option<String> {
    let id = id.to_ascii_lowercase();
    content
        .split_whitespace()
        .filter(|t| is_usb_storage_quirks(t))
        .flat_map(|t| t[USB_STORAGE_QUIRKS.len()..].split(','))
        .find_map(|e| {
            e.to_ascii_lowercase()
                .strip_prefix(id.as_str())
                .and_then(|rest| rest.strip_prefix(':'))
                .map(str::to_string)
        })
}

pub const USB_STORAGE_QUIRKS: &str = "usb-storage.quirks=";
/// The kernel's usb-storage quirks buffer holds 127 characters and rejects
/// a longer value outright, which would drop every entry.
pub const USB_STORAGE_QUIRKS_MAX_LEN: usize = 127;

#[derive(Debug, PartialEq)]
pub enum UasQuirkPlan {
    UpToDate,
    Skip(String),
    Write { content: String, added: String },
}

/// Work out the cmdline.txt change that adds a `:u` entry for each known
/// device missing from `usb-storage.quirks=`. Only that parameter counts:
/// others (such as `usbcore.quirks=`) can name the same vendor:product
/// without disabling UAS. An existing entry with other flags was set by
/// hand and is left alone. A cmdline.txt of more than one non-empty line is
/// left alone too: the kernel command line is its first line, and editing
/// it as a whole could move a stray line's tokens into it.
pub fn plan_uas_quirks(content: &str, known: &[&str]) -> UasQuirkPlan {
    if content.lines().filter(|l| !l.trim().is_empty()).count() > 1 {
        return UasQuirkPlan::Skip(
            "cmdline.txt has more than one line (it must be one line)".to_string(),
        );
    }
    let params: Vec<&str> = content
        .split_whitespace()
        .filter(|t| is_usb_storage_quirks(t))
        .collect();
    if params.len() > 1 {
        return UasQuirkPlan::Skip(
            "cmdline.txt has more than one usb-storage.quirks= parameter".to_string(),
        );
    }
    let existing = params
        .first()
        .map(|t| &t[USB_STORAGE_QUIRKS.len()..])
        .unwrap_or("");
    let existing_lower = existing.to_ascii_lowercase();
    let present = |id: &str| {
        let id = id.to_ascii_lowercase();
        existing_lower.split(',').any(|e| {
            e.strip_prefix(id.as_str())
                .is_some_and(|rest| rest.starts_with(':'))
        })
    };
    let new_entries: Vec<String> = known
        .iter()
        .filter(|id| !present(id))
        .map(|id| format!("{id}:u"))
        .collect();
    if new_entries.is_empty() {
        return UasQuirkPlan::UpToDate;
    }

    let added = new_entries.join(",");
    let new_value = if existing.is_empty() {
        added.clone()
    } else {
        format!("{existing},{added}")
    };
    if new_value.len() > USB_STORAGE_QUIRKS_MAX_LEN {
        return UasQuirkPlan::Skip(format!(
            "usb-storage.quirks would be {} characters (kernel limit {})",
            new_value.len(),
            USB_STORAGE_QUIRKS_MAX_LEN
        ));
    }

    let new_param = format!("{USB_STORAGE_QUIRKS}{new_value}");
    let content = if params.is_empty() && content.trim().is_empty() {
        format!("{new_param}\n")
    } else if params.is_empty() {
        format!("{} {new_param}\n", content.trim())
    } else {
        let tokens: Vec<&str> = content
            .split_whitespace()
            .map(|t| {
                if is_usb_storage_quirks(t) {
                    new_param.as_str()
                } else {
                    t
                }
            })
            .collect();
        format!("{}\n", tokens.join(" "))
    };
    UasQuirkPlan::Write { content, added }
}

/// The kernel treats `-` and `_` in parameter names as the same, so
/// `usb_storage.quirks=` is this parameter too.
pub fn is_usb_storage_quirks(token: &str) -> bool {
    token.starts_with(USB_STORAGE_QUIRKS) || token.starts_with("usb_storage.quirks=")
}

#[cfg(test)]
mod tests {
    use super::*;

    const KNOWN: &[&str] = &["04e8:61f5", "04e8:6200", "04e8:6201"];

    fn written(plan: UasQuirkPlan) -> (String, String) {
        match plan {
            UasQuirkPlan::Write { content, added } => (content, added),
            other => panic!("expected a write, got {other:?}"),
        }
    }

    #[test]
    fn adds_a_new_parameter_when_none_exists() {
        let (content, added) = written(plan_uas_quirks("console=tty1 rootwait ro\n", KNOWN));
        assert_eq!(added, "04e8:61f5:u,04e8:6200:u,04e8:6201:u");
        assert_eq!(
            content,
            "console=tty1 rootwait ro usb-storage.quirks=04e8:61f5:u,04e8:6200:u,04e8:6201:u\n"
        );
    }

    #[test]
    fn appends_only_missing_ids_to_the_existing_parameter() {
        let (content, added) = written(plan_uas_quirks(
            "rootwait usb-storage.quirks=04e8:61f5:u ro\n",
            KNOWN,
        ));
        assert_eq!(added, "04e8:6200:u,04e8:6201:u");
        assert_eq!(
            content,
            "rootwait usb-storage.quirks=04e8:61f5:u,04e8:6200:u,04e8:6201:u ro\n"
        );
    }

    #[test]
    fn an_id_in_usbcore_quirks_does_not_count() {
        let cmdline =
            "rootwait usb-storage.quirks=04e8:61f5:u usbcore.quirks=04e8:6200:k,04e8:6201:k\n";
        let (content, added) = written(plan_uas_quirks(cmdline, KNOWN));
        assert_eq!(added, "04e8:6200:u,04e8:6201:u");
        assert!(content.contains("usb-storage.quirks=04e8:61f5:u,04e8:6200:u,04e8:6201:u "));
        assert!(content.contains("usbcore.quirks=04e8:6200:k,04e8:6201:k"));
    }

    #[test]
    fn up_to_date_when_every_id_is_present() {
        let cmdline = "rootwait usb-storage.quirks=04e8:61f5:u,04e8:6200:u,04e8:6201:u\n";
        assert_eq!(plan_uas_quirks(cmdline, KNOWN), UasQuirkPlan::UpToDate);
    }

    #[test]
    fn a_hand_set_entry_with_other_flags_is_left_alone() {
        let cmdline = "usb-storage.quirks=04e8:61f5:u,04e8:6200:s,04e8:6201:u\n";
        assert_eq!(plan_uas_quirks(cmdline, KNOWN), UasQuirkPlan::UpToDate);
    }

    #[test]
    fn the_underscore_spelling_is_the_same_parameter() {
        let (content, added) = written(plan_uas_quirks(
            "rootwait usb_storage.quirks=174c:55aa:mu\n",
            KNOWN,
        ));
        assert_eq!(added, "04e8:61f5:u,04e8:6200:u,04e8:6201:u");
        assert_eq!(
            content,
            "rootwait usb-storage.quirks=174c:55aa:mu,04e8:61f5:u,04e8:6200:u,04e8:6201:u\n"
        );
    }

    #[test]
    fn mixed_spellings_count_as_a_duplicate() {
        let cmdline = "usb-storage.quirks=04e8:61f5:u usb_storage.quirks=152d:0578:u\n";
        assert!(matches!(
            plan_uas_quirks(cmdline, KNOWN),
            UasQuirkPlan::Skip(_)
        ));
    }

    #[test]
    fn ids_match_regardless_of_case() {
        let cmdline = "usb-storage.quirks=04E8:61F5:u,04E8:6200:s,04e8:6201:u\n";
        assert_eq!(plan_uas_quirks(cmdline, KNOWN), UasQuirkPlan::UpToDate);
    }

    #[test]
    fn a_longer_id_is_not_mistaken_for_a_known_one() {
        let (_, added) = written(plan_uas_quirks(
            "usb-storage.quirks=04e8:61f5:u,04e8:62001:u,04e8:6201:u\n",
            KNOWN,
        ));
        assert_eq!(added, "04e8:6200:u");
    }

    #[test]
    fn skips_when_the_parameter_appears_twice() {
        let cmdline = "usb-storage.quirks=04e8:61f5:u rootwait usb-storage.quirks=152d:0578:u\n";
        assert!(matches!(
            plan_uas_quirks(cmdline, KNOWN),
            UasQuirkPlan::Skip(_)
        ));
    }

    #[test]
    fn skips_when_the_value_would_pass_the_kernel_limit() {
        let long = ["1234:5678:u"; 10].join(",");
        let cmdline = format!("usb-storage.quirks={long}\n");
        assert!(matches!(
            plan_uas_quirks(&cmdline, KNOWN),
            UasQuirkPlan::Skip(_)
        ));
    }

    #[test]
    fn the_full_known_list_fits_on_a_fresh_cmdline() {
        let ids = known_uas_quirk_ids();
        let (content, added) = written(plan_uas_quirks("console=tty1 rootwait\n", &ids));
        assert_eq!(added.len(), 83, "7 entries of 11 characters plus 6 commas");
        assert!(added.len() <= USB_STORAGE_QUIRKS_MAX_LEN);
        assert!(content.contains("04e8:4001:u"));
        assert!(content.ends_with('\n') && content.lines().count() == 1);
    }

    #[test]
    fn the_known_list_plus_user_entries_over_the_limit_is_skipped() {
        let ids = known_uas_quirk_ids();
        // Four hand-set entries (47 chars) plus the 83-character list is 131.
        let cmdline = "usb-storage.quirks=1111:1111:u,2222:2222:u,3333:3333:u,4444:4444:u\n";
        assert!(matches!(plan_uas_quirks(cmdline, &ids), UasQuirkPlan::Skip(_)));
    }

    #[test]
    fn known_ids_are_unique_lowercase_and_well_formed() {
        let ids = known_uas_quirk_ids();
        let re = |id: &str| {
            id.len() == 9
                && id.as_bytes()[4] == b':'
                && id
                    .chars()
                    .filter(|c| *c != ':')
                    .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
        };
        for id in &ids {
            assert!(re(id), "{id}");
        }
        let mut sorted = ids.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), ids.len());
        assert!(ids.len() <= 10, "the kernel buffer holds at most 10 entries");
    }

    #[test]
    fn is_known_ignores_case_and_the_sandisk_e30_is_not_on_the_list() {
        assert!(is_known("04e8:4001"));
        assert!(is_known("04E8:4001"));
        assert!(!is_known("0781:55b0"));
        assert!(!is_known("0781:55e8"));
    }

    #[test]
    fn entry_flags_reads_one_entry() {
        let c = "rootwait usb_storage.quirks=1234:5678:mu,0781:55B0:,04e8:4001:u\n";
        assert_eq!(entry_flags(c, "1234:5678").as_deref(), Some("mu"));
        assert_eq!(entry_flags(c, "0781:55b0").as_deref(), Some(""));
        assert_eq!(entry_flags(c, "04e8:4001").as_deref(), Some("u"));
        assert_eq!(entry_flags(c, "04e8:4011"), None);
        assert_eq!(entry_flags("usbcore.quirks=04e8:4011:u", "04e8:4011"), None);
    }

    #[test]
    fn a_cmdline_of_more_than_one_line_is_left_alone() {
        for c in [
            "root=PARTUUID=1 rootwait usb-storage.quirks=1234:5678:u\nroot=/dev/sda1\n",
            "root=PARTUUID=1 rootwait\nconsole=tty1\n",
        ] {
            assert!(matches!(plan_uas_quirks(c, &["0781:55b0"]), UasQuirkPlan::Skip(_)), "{c}");
        }
        // Trailing blank lines are fine.
        let (content, _) = written(plan_uas_quirks("root=PARTUUID=1 rootwait\n\n", &["0781:55b0"]));
        assert_eq!(content, "root=PARTUUID=1 rootwait usb-storage.quirks=0781:55b0:u\n");
    }

    #[test]
    fn upper_case_e30_entry_counts_as_present() {
        assert_eq!(
            plan_uas_quirks("usb-storage.quirks=0781:55B0:u\n", &["0781:55b0"]),
            UasQuirkPlan::UpToDate
        );
        assert!(has_entry("rootwait usb-storage.quirks=0781:55B0:u\n", "0781:55b0"));
    }

    #[test]
    fn has_entry_counts_any_flags_and_both_spellings_only_in_usb_storage() {
        assert!(has_entry("usb_storage.quirks=04e8:4001:u,0781:55b0:s", "0781:55b0"));
        assert!(!has_entry("usbcore.quirks=0781:55b0:k", "0781:55b0"));
        assert!(!has_entry("usb-storage.quirks=0781:55b01:u", "0781:55b0"));
        assert!(!has_entry("rootwait", "0781:55b0"));
    }

    #[test]
    fn a_single_id_plan_keeps_foreign_entries_and_flags() {
        let (content, added) = written(plan_uas_quirks(
            "rootwait usb-storage.quirks=1234:5678:mu,04e8:4001:s ro\n",
            &["0781:55b0"],
        ));
        assert_eq!(added, "0781:55b0:u");
        assert_eq!(
            content,
            "rootwait usb-storage.quirks=1234:5678:mu,04e8:4001:s,0781:55b0:u ro\n"
        );
    }

    #[test]
    fn a_single_id_plan_at_120_characters_is_skipped() {
        // Ten entries of 12 with the comma minus one comma: 119 characters,
        // and one more entry would take it to 131.
        let long = ["1234:5678:u"; 10].join(",");
        assert_eq!(long.len(), 119);
        let cmdline = format!("usb-storage.quirks={long}\n");
        assert!(matches!(plan_uas_quirks(&cmdline, &["0781:55b0"]), UasQuirkPlan::Skip(_)));
    }

    #[test]
    fn a_single_id_plan_on_an_empty_cmdline() {
        let (content, _) = written(plan_uas_quirks("", &["0781:55b0"]));
        assert_eq!(content, "usb-storage.quirks=0781:55b0:u\n");
    }

    /// The shell twin in setup-sentryusb must list the same ids in the same order.
    #[test]
    fn shell_list_matches_the_rust_list() {
        let script = include_str!("../../../setup/pi/setup-sentryusb");
        let start = script
            .find("KNOWN_UAS_QUIRK_DEVICES=(")
            .expect("KNOWN_UAS_QUIRK_DEVICES is missing from setup-sentryusb");
        let body = &script[start + "KNOWN_UAS_QUIRK_DEVICES=(".len()..];
        let body = &body[..body.find("\n)").expect("unterminated KNOWN_UAS_QUIRK_DEVICES")];
        let shell: Vec<String> = body
            .lines()
            .map(|l| l.split('#').next().unwrap_or("").trim().trim_matches('"').to_string())
            .filter(|l| !l.is_empty())
            .collect();
        let rust: Vec<String> = known_uas_quirk_ids().iter().map(|s| s.to_string()).collect();
        assert_eq!(shell, rust);
    }
}
