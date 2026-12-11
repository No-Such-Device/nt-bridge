//! Embedded disting NT operator skill and condensed user manual reference.
//!
//! Backed directly by `skills/disting-nt-operator/` via `include_str!`, so the
//! MCP tool (`show_guide`), CLI (`nt-bridge skill`), and repo skill files share
//! one single source of truth.

use crate::view::{ToolError, code};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// The full Agent Skill file (including YAML frontmatter) for installation or CLI output.
pub const SKILL_MD: &str = include_str!("../skills/disting-nt-operator/SKILL.md");

pub struct Topic {
    pub id: &'static str,
    pub title: &'static str,
    pub summary: &'static str,
    pub filename: &'static str,
    pub aliases: &'static [&'static str],
    pub content: &'static str,
}

pub const TOPICS: &[Topic] = &[
    Topic {
        id: "signal-flow",
        title: "Signal Flow, Busses, and Routing",
        summary: "64-bus layout (inputs 1-12, outputs 13-20, aux 21-64), slot execution order, Add vs Replace, bypass != thru, Feedback Receive/Send (fbrx/fbtx), and EoC presets.",
        filename: "signal-flow-and-routing.md",
        aliases: &[
            "routing", "busses", "buses", "bus", "feedback", "eoc", "bypass",
        ],
        content: include_str!(
            "../skills/disting-nt-operator/references/signal-flow-and-routing.md"
        ),
    },
    Topic {
        id: "mappings",
        title: "Mappings (CV, MIDI, I2C) and Performance Page",
        summary: "Additive CV mappings (Volts/Delta formula, Own/Module/Slot sources, Gate/Unipolar), MIDI (14-bit CCs, NRPNs, soft takeover, Send CCs), I2C (0-16383), and 30-slot Performance Page + Knob Recorders.",
        filename: "mappings-and-performance.md",
        aliases: &[
            "cv",
            "midi",
            "i2c",
            "performance",
            "perf",
            "perf-page",
            "knob-recorders",
        ],
        content: include_str!(
            "../skills/disting-nt-operator/references/mappings-and-performance.md"
        ),
    },
    Topic {
        id: "presets",
        title: "Presets, Specifications, Memory, and CPU",
        summary: "No auto-save, save paths & Program Change #N naming, 40-slot cap, specifications (audio interrupt & parameter renumbering), 4 memory pools (SRAM/DRAM/DTC/ITC), and CPU <90% / overload mute recovery.",
        filename: "presets-and-memory.md",
        aliases: &[
            "memory",
            "cpu",
            "overload",
            "specifications",
            "specs",
            "save",
            "program-change",
        ],
        content: include_str!("../skills/disting-nt-operator/references/presets-and-memory.md"),
    },
    Topic {
        id: "polysynths",
        title: "Polysynths, Chords/Arpeggiator, and Microtuning",
        summary: "Note range splits, velocity/pressure curves, consecutive CV chord gates (5V max velocity), MPE lower/upper zones, Shape/SATB/Tintinnabuli chords & arp, Sustain Synth vs Piano, Scala (.scl/.kbm/From SysEx) and MTS.",
        filename: "polysynths-and-tuning.md",
        aliases: &[
            "poly",
            "chords",
            "arp",
            "arpeggiator",
            "mpe",
            "tuning",
            "microtuning",
            "scala",
            "mts",
        ],
        content: include_str!("../skills/disting-nt-operator/references/polysynths-and-tuning.md"),
    },
    Topic {
        id: "sd-card",
        title: "MicroSD Card, Samples, Wavetables, Plug-ins, and Scripts",
        summary: "FAT32/exFAT folder layout, sample naming (_A2, _SW40, _V1_RR1) & WAV loops, wavetable frame detection (-256 / 2048 Serum / 600), C++ plug-ins (.o) rescan rules, and Lua Script / Three Pot bypass gotcha.",
        filename: "sd-card-and-plugins.md",
        aliases: &[
            "sd",
            "samples",
            "wavetables",
            "plugins",
            "plug-ins",
            "lua",
            "three-pot",
            "scripts",
            "fmsyx",
        ],
        content: include_str!("../skills/disting-nt-operator/references/sd-card-and-plugins.md"),
    },
    Topic {
        id: "controls",
        title: "Hardware I/O, Front-Panel Controls, Settings, and Recovery",
        summary: "3.5mm TS DC-coupled jacks (±12V/±3.5V in, ±11V out, rear out 7-8), NTX-8CV/ES-5 bus mapping, front-panel shortcuts & remote_control, flash settings, sample rate/block size, RTC, calibration, USB disk mode & fault reboot.",
        filename: "controls-and-settings.md",
        aliases: &[
            "hardware",
            "io",
            "settings",
            "front-panel",
            "remote",
            "calibration",
            "ntx",
            "es5",
            "recovery",
            "troubleshooting",
        ],
        content: include_str!("../skills/disting-nt-operator/references/controls-and-settings.md"),
    },
];

/// `SKILL.md` with its leading YAML frontmatter stripped, for MCP tool output.
pub fn overview_body() -> &'static str {
    if let Some(rest) = SKILL_MD.strip_prefix("---\n")
        && let Some((_, body)) = rest.split_once("\n---\n")
    {
        return body.trim_start_matches('\n');
    }
    SKILL_MD
}

fn normalize(s: &str) -> String {
    s.trim()
        .trim_end_matches(".md")
        .to_ascii_lowercase()
        .replace(['_', ' '], "-")
}

/// Resolve a topic name, alias, or filename. Returns `None` for unknown names.
pub fn find_topic(name: &str) -> Option<&'static Topic> {
    let want = normalize(name);
    let want_file = name
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase();
    TOPICS.iter().find(|t| {
        t.id == want
            || t.filename.eq_ignore_ascii_case(&want_file)
            || normalize(t.filename) == want
            || t.aliases.iter().any(|&a| a == want)
    })
}

fn topics_json() -> Value {
    json!(
        TOPICS
            .iter()
            .map(|t| json!({
                "topic": t.id,
                "title": t.title,
                "summary": t.summary,
            }))
            .collect::<Vec<_>>()
    )
}

struct Section<'a> {
    topic: &'a str,
    heading: &'a str,
    body: &'a str,
}

fn split_sections<'a>(topic: &'a str, doc: &'a str) -> Vec<Section<'a>> {
    let mut out = Vec::new();
    let mut heading = topic;
    let mut start = 0usize;
    let mut pos = 0usize;
    for line in doc.split_inclusive('\n') {
        if line.starts_with("## ") || line.starts_with("### ") {
            let chunk = doc[start..pos].trim();
            if !chunk.is_empty() {
                out.push(Section {
                    topic,
                    heading,
                    body: chunk,
                });
            }
            heading = line.trim_start_matches('#').trim();
            start = pos;
        }
        pos += line.len();
    }
    let tail = doc[start..].trim();
    if !tail.is_empty() {
        out.push(Section {
            topic,
            heading,
            body: tail,
        });
    }
    out
}

fn search(query: &str) -> Value {
    let q = query.trim();
    let q_low = q.to_ascii_lowercase();
    let words: Vec<&str> = q_low
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-' && c != '#')
        .filter(|w| w.len() >= 2)
        .collect();

    // Search deep-dive manual topics first so substantive sections beat
    // overview pointer lines on equal scores.
    let mut docs: Vec<(&str, &str)> = TOPICS.iter().map(|t| (t.id, t.content)).collect();
    docs.push(("overview", overview_body()));

    let mut scored: Vec<(usize, Section<'_>)> = Vec::new();
    for (topic, content) in docs {
        for sec in split_sections(topic, content) {
            if topic == "overview" && sec.heading.eq_ignore_ascii_case("Deep-Dive References") {
                continue;
            }
            let hay = sec.body.to_ascii_lowercase();
            let head = sec.heading.to_ascii_lowercase();
            let mut score = 0usize;
            if head.contains(&q_low) {
                score += 10;
            }
            if hay.contains(&q_low) {
                score += 5;
            }
            if !words.is_empty() && words.iter().all(|w| hay.contains(w)) {
                score += 4;
            } else {
                let hits = words.iter().filter(|w| hay.contains(*w)).count();
                if hits > 0 {
                    score += hits;
                }
            }
            if score > 0 {
                scored.push((score, sec));
            }
        }
    }
    scored.sort_by_key(|s| std::cmp::Reverse(s.0));
    scored.truncate(8);

    let matches: Vec<Value> = scored
        .into_iter()
        .map(|(_, s)| {
            json!({
                "topic": s.topic,
                "heading": s.heading,
                "content": s.body,
            })
        })
        .collect();

    json!({
        "query": q,
        "matches": matches,
        "topics": topics_json(),
    })
}

/// Serve the MCP `show_guide` tool: overview by default, a focused deep-dive
/// topic, or a keyword search across the condensed official manual.
pub fn show(topic: Option<&str>, query: Option<&str>) -> Result<Value, ToolError> {
    if let Some(q) = query.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(search(q));
    }
    let Some(raw) = topic.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(json!({
            "topic": "overview",
            "title": "disting NT Expert Operator Guide",
            "content": overview_body(),
            "topics": topics_json(),
        }));
    };
    let norm = normalize(raw);
    if matches!(norm.as_str(), "overview" | "skill" | "index" | "all") {
        return Ok(json!({
            "topic": "overview",
            "title": "disting NT Expert Operator Guide",
            "content": overview_body(),
            "topics": topics_json(),
        }));
    }
    let Some(found) = find_topic(raw) else {
        let names = TOPICS.iter().map(|t| t.id).collect::<Vec<_>>().join(", ");
        return Err(ToolError::new(
            code::NOT_FOUND,
            format!(
                "no guide topic \"{raw}\"; valid topics: overview, {names} (or pass `query` to search)"
            ),
        )
        .with_current(json!({ "topics": topics_json() })));
    };
    Ok(json!({
        "topic": found.id,
        "title": found.title,
        "content": found.content,
        "topics": topics_json(),
    }))
}

/// Write `SKILL.md` and `references/*.md` into `dir` so any coding agent can
/// load the built-in disting NT operator skill directly from disk.
pub fn install(dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let refs_dir = dir.join("references");
    std::fs::create_dir_all(&refs_dir)?;
    let mut written = Vec::with_capacity(1 + TOPICS.len());
    let skill_path = dir.join("SKILL.md");
    std::fs::write(&skill_path, SKILL_MD)?;
    written.push(skill_path);
    for topic in TOPICS {
        let p = refs_dir.join(topic.filename);
        std::fs::write(&p, topic.content)?;
        written.push(p);
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skill_frontmatter_and_reference_links_match_embedded_topics() {
        assert!(SKILL_MD.starts_with("---\nname: disting-nt-operator\n"));
        assert!(!overview_body().starts_with("---"));
        for t in TOPICS {
            let link = format!("references/{}", t.filename);
            assert!(SKILL_MD.contains(&link), "SKILL.md should link to {link}");
            assert!(!t.content.trim().is_empty(), "topic {} is empty", t.id);
        }
    }

    #[test]
    fn show_resolves_overview_topics_aliases_queries_and_guides_on_unknown() {
        let ov = show(None, None).unwrap();
        assert_eq!(ov["topic"], "overview");
        assert!(ov["content"].as_str().unwrap().contains("64-bus"));
        assert_eq!(ov["topics"].as_array().unwrap().len(), TOPICS.len());

        let routing = show(Some("routing"), None).unwrap();
        assert_eq!(routing["topic"], "signal-flow");
        assert!(routing["content"].as_str().unwrap().contains("fbrx"));

        let sd = show(Some("sd-card-and-plugins.md"), None).unwrap();
        assert_eq!(sd["topic"], "sd-card");

        let hit = show(None, Some("Serum")).unwrap();
        assert_eq!(hit["matches"][0]["topic"], "sd-card");
        assert!(
            hit["matches"][0]["content"]
                .as_str()
                .unwrap()
                .contains("2048")
        );

        let e = show(Some("nonexistent"), None).unwrap_err();
        assert_eq!(e.code, code::NOT_FOUND);
        assert!(e.message.contains("signal-flow"));
        assert_eq!(
            e.current.unwrap()["topics"].as_array().unwrap().len(),
            TOPICS.len()
        );
    }

    #[test]
    fn install_writes_skill_and_all_references() {
        let dir = std::env::temp_dir().join(format!("nt-bridge-skill-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let written = install(&dir).unwrap();
        assert_eq!(written.len(), 1 + TOPICS.len());
        assert_eq!(
            std::fs::read_to_string(dir.join("SKILL.md")).unwrap(),
            SKILL_MD
        );
        for t in TOPICS {
            assert_eq!(
                std::fs::read_to_string(dir.join("references").join(t.filename)).unwrap(),
                t.content
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
