//! Shortens Pier's shared state to the room a packet has. Pier writes it for reading in full, with
//! long decision lists before the last handoff, so cutting it off at the end would drop the part
//! the next agent needs most.

/// Sections in the order they earn their place. Titles not listed come last.
const ORDER: [&str; 10] =
    ["Last handoff", "Before you resume", "Open reviews", "Brief", "Waiting on the person", "Working now", "Auto-saved progress", "Latest", "Unconfirmed decisions", "Decisions"];

struct Section<'a> {
    title: &'a str,
    text: &'a str,
}

fn sections(body: &str) -> Vec<Section<'_>> {
    let mut starts: Vec<usize> = body.match_indices("\n## ").map(|(i, _)| i + 1).collect();
    starts.insert(0, 0);
    let ends = starts.iter().skip(1).copied().chain([body.len()]);
    starts.iter().zip(ends).map(|(&a, b)| Section { title: body[a..b].lines().next().and_then(|l| l.strip_prefix("## ")).unwrap_or(""), text: body[a..b].trim_end() }).collect()
}

fn rank(title: &str) -> usize {
    if title.is_empty() {
        return 0; // what the snapshot is, and when it was made
    }
    ORDER.iter().position(|t| title.starts_with(t)).unwrap_or(ORDER.len()) + 1
}

/// Whole lines from the start.
fn head(text: &str, room: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for l in text.lines() {
        let n = l.chars().count() + 1;
        if used + n > room {
            break;
        }
        used += n;
        out.push_str(l);
        out.push('\n');
    }
    if out.is_empty() || (out.starts_with("## ") && out.lines().count() == 1) {
        // One very long line: part of it says more than nothing.
        out = text.chars().take(room).collect();
    }
    out.trim_end().to_string()
}

/// The newest entries of the log, which lists the oldest first. The newest handoff always goes in,
/// even when later entries push it back. An entry's further lines are indented.
fn newest(text: &str, room: usize) -> String {
    let mut lines = text.lines();
    let title = lines.next().unwrap_or("");
    let mut entries: Vec<String> = vec![];
    for l in lines {
        match entries.last_mut() {
            Some(e) if !l.starts_with("- ") => {
                e.push('\n');
                e.push_str(l);
            }
            _ => entries.push(l.into()),
        }
    }
    let handoff = entries.iter().rposition(|e| e.lines().next().is_some_and(|l| l.ends_with(" — handoff")));
    let mut left = room.saturating_sub(title.chars().count() + 1);
    let mut keep = vec![false; entries.len()];
    for i in handoff.into_iter().chain((0..entries.len()).rev()) {
        if keep[i] {
            continue;
        }
        let n = entries[i].chars().count() + 1;
        if n > left {
            if (handoff == Some(i) || !keep.iter().any(|&k| k)) && left > 1 {
                entries[i] = head(&entries[i], left);
                left = 0;
                keep[i] = true;
                continue;
            }
            break;
        }
        left -= n;
        keep[i] = true;
    }
    let kept: Vec<&str> = entries.iter().zip(&keep).filter(|(_, k)| **k).map(|(e, _)| e.as_str()).collect();
    if kept.is_empty() {
        return String::new();
    }
    format!("{title}\n{}", kept.join("\n"))
}

/// `body` in at most `room` characters, and whether anything was left out.
pub fn fit(body: &str, room: usize) -> (String, bool) {
    if body.chars().count() <= room {
        return (body.into(), false);
    }
    let all = sections(body);
    let mut order: Vec<usize> = (0..all.len()).collect();
    order.sort_by_key(|&i| rank(all[i].title));
    let mut out = vec![String::new(); all.len()];
    let mut left = room;
    for i in order {
        let s = &all[i];
        let len = s.text.chars().count() + 2;
        // The handoff may take all that's left, the log most of it, and a long list in between half.
        let most = match rank(s.title) {
            0..=2 | 10 => left,
            8 => left * 4 / 5,
            _ => left / 2,
        };
        if len <= most {
            out[i] = s.text.into();
        } else if most > 80 {
            out[i] = if s.title.starts_with("Latest") { newest(s.text, most - 2) } else { head(s.text, most - 2) };
            // A heading with nothing under it says nothing.
            if out[i].lines().count() < 2 && out[i].starts_with("## ") {
                out[i].clear();
            }
        }
        if !out[i].is_empty() {
            left = left.saturating_sub(out[i].chars().count() + 2);
        }
    }
    (out.into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n\n"), true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> String {
        let many: String = (0..60).map(|i| format!("- [d{i}] decision {i} {}\n", "x".repeat(200))).collect();
        format!(
            "# Context: pier\n> notes\n\n## Brief\nShip it\n\n## Decisions (confirmed by the person)\n{many}\n## Before you resume\n- Checkout: commit abc\n\n## Latest\n{}- 2026-12-25 10:00 codex — handoff\n  Done: the parser\n  Next: wire the CLI\n- 2026-12-25 11:00 claude — a later step\n",
            (0..30).map(|i| format!("- 2026-12-24 09:{i:02} codex — old step {i} {}\n", "y".repeat(150))).collect::<String>()
        )
    }

    #[test]
    fn the_last_handoff_survives_long_lists() {
        let (t, cut) = fit(&sample(), 2500);
        assert!(cut);
        assert!(t.chars().count() <= 2500, "{}", t.chars().count());
        for want in ["# Context: pier", "Ship it", "commit abc", "Next: wire the CLI", "a later step", "[d0]"] {
            assert!(t.contains(want), "missing {want}:\n{t}");
        }
        assert!(!t.contains("old step 0 "));
        assert!(t.find("## Brief").unwrap() < t.find("## Latest").unwrap(), "the order stays");
    }

    #[test]
    fn short_or_shapeless_text_is_left_as_it_is() {
        assert_eq!(fit("# a\n\n## b\nc", 100), ("# a\n\n## b\nc".into(), false));
        let (t, cut) = fit(&"é".repeat(500), 100);
        assert!(cut && t == "é".repeat(98), "{t}");
        for room in [0, 1, 50, 81, 200, 700] {
            assert!(fit(&sample(), room).0.chars().count() <= room.max(1), "{room}");
        }
    }

    #[test]
    fn a_handoff_with_its_own_section_is_kept_too() {
        let s = sample().replace("## Latest", "## Last handoff\n- codex — handoff\n  Next: the real one\n\n## Latest");
        assert!(fit(&s, 1200).0.contains("Next: the real one"));
    }
}

#[cfg(test)]
mod clipping {
    use super::*;

    #[test]
    fn long_first_line_keeps_the_handoff_action() {
        let body = format!("## Last handoff\nNext: ship {}", "x".repeat(400));
        assert!(fit(&body, 200).0.contains("Next: ship"));
    }

    #[test]
    fn oversized_latest_entry_keeps_recent_evidence() {
        let body = format!("## Latest\n- older\n- newest {}", "x".repeat(400));
        assert!(fit(&body, 300).0.contains("newest"));
    }

    #[test]
    fn limited_room_still_shows_the_embedded_handoff() {
        let body = format!("## Latest\n- editor — handoff\n  Next: repair\n  {}", "x".repeat(400));
        assert!(fit(&body, 220).0.contains("Next: repair"));
    }

    #[test]
    fn open_reviews_survive_decision_history() {
        let body = format!("## Decisions\n{}\n## Open reviews\n- Retest parser", "- rule\n".repeat(200));
        assert!(fit(&body, 500).0.contains("Retest parser"));
    }

    #[test]
    fn checkpoint_survives_when_it_is_the_only_recent_work() {
        let body = format!("## Decisions\n{}\n## Auto-saved progress (checkpoints, not handoffs)\n- running tests", "- rule\n".repeat(200));
        assert!(fit(&body, 500).0.contains("running tests"));
    }
}
