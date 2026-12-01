//! Current legislators and committee assignments from the public-domain
//! `unitedstates/congress-legislators` dataset.

use crate::http::Http;
use anyhow::Result;
use serde::Deserialize;
use std::collections::HashMap;

const BASE: &str = "https://raw.githubusercontent.com/unitedstates/congress-legislators/main";

#[derive(Debug, Clone, PartialEq)]
pub struct Politician {
    pub bioguide_id: String,
    pub full_name: String,
    pub first_name: String,
    pub last_name: String,
    pub chamber: &'static str,
    pub state: String,
    pub district: Option<i32>,
    pub party: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Committee {
    pub code: String,
    pub name: String,
    pub chamber: String,
    pub parent_code: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Membership {
    pub bioguide_id: String,
    pub committee_code: String,
    pub title: Option<String>,
    pub rank: Option<i32>,
    pub party_side: Option<String>,
    pub is_leader: bool,
    pub is_ranking: bool,
}

#[derive(Deserialize)]
struct RawLegislator {
    id: RawIds,
    name: RawName,
    terms: Vec<RawTerm>,
}
#[derive(Deserialize)]
struct RawIds {
    bioguide: String,
}
#[derive(Deserialize)]
struct RawName {
    first: String,
    last: String,
    official_full: Option<String>,
}
#[derive(Deserialize)]
struct RawTerm {
    #[serde(rename = "type")]
    kind: String,
    state: String,
    district: Option<i32>,
    party: Option<String>,
}
#[derive(Deserialize)]
struct RawCommittee {
    #[serde(rename = "type")]
    kind: String,
    name: String,
    thomas_id: String,
    #[serde(default)]
    subcommittees: Vec<RawSub>,
}
#[derive(Deserialize)]
struct RawSub {
    name: String,
    thomas_id: String,
}
#[derive(Deserialize)]
struct RawMember {
    bioguide: Option<String>,
    party: Option<String>,
    rank: Option<i32>,
    title: Option<String>,
}

pub fn parse_legislators(yaml: &str) -> Result<Vec<Politician>> {
    let raw: Vec<RawLegislator> = serde_yaml::from_str(yaml)?;
    Ok(raw
        .into_iter()
        .filter_map(|l| {
            let term = l.terms.into_iter().last()?;
            Some(Politician {
                full_name: l
                    .name
                    .official_full
                    .unwrap_or_else(|| format!("{} {}", l.name.first, l.name.last)),
                bioguide_id: l.id.bioguide,
                first_name: l.name.first,
                last_name: l.name.last,
                chamber: if term.kind == "sen" {
                    "senate"
                } else {
                    "house"
                },
                state: term.state,
                district: if term.kind == "sen" {
                    None
                } else {
                    term.district
                },
                party: term.party,
            })
        })
        .collect())
}

pub fn parse_committees(yaml: &str) -> Result<Vec<Committee>> {
    let raw: Vec<RawCommittee> = serde_yaml::from_str(yaml)?;
    let mut out = Vec::new();
    for c in raw {
        for s in &c.subcommittees {
            out.push(Committee {
                code: format!("{}{}", c.thomas_id, s.thomas_id),
                name: format!("{} — Subcommittee on {}", c.name, s.name),
                chamber: c.kind.clone(),
                parent_code: Some(c.thomas_id.clone()),
            });
        }
        out.insert(
            out.len() - c.subcommittees.len(),
            Committee {
                code: c.thomas_id,
                name: c.name,
                chamber: c.kind,
                parent_code: None,
            },
        );
    }
    Ok(out)
}

/// Whether a committee title means the member chairs the committee.
pub fn is_chair_title(title: &str) -> bool {
    let t = title.to_lowercase();
    !t.contains("vice") && (t.contains("chair") || t == "cochairman")
}

pub fn parse_memberships(yaml: &str) -> Result<Vec<Membership>> {
    let raw: HashMap<String, Vec<RawMember>> = serde_yaml::from_str(yaml)?;
    let mut out: Vec<Membership> = raw
        .into_iter()
        .flat_map(|(code, members)| {
            members.into_iter().filter_map(move |m| {
                let title = m.title.clone();
                Some(Membership {
                    bioguide_id: m.bioguide?,
                    committee_code: code.clone(),
                    is_leader: title.as_deref().is_some_and(is_chair_title),
                    is_ranking: title
                        .as_deref()
                        .is_some_and(|t| t.eq_ignore_ascii_case("ranking member")),
                    title,
                    rank: m.rank,
                    party_side: m.party,
                })
            })
        })
        .collect();
    out.sort_by(|a, b| (&a.committee_code, a.rank).cmp(&(&b.committee_code, b.rank)));
    Ok(out)
}

pub struct Dataset {
    pub politicians: Vec<Politician>,
    pub committees: Vec<Committee>,
    pub memberships: Vec<Membership>,
}

pub fn fetch(http: &Http) -> Result<Dataset> {
    Ok(Dataset {
        politicians: parse_legislators(
            &http.get_text(&format!("{BASE}/legislators-current.yaml"))?,
        )?,
        committees: parse_committees(&http.get_text(&format!("{BASE}/committees-current.yaml"))?)?,
        memberships: parse_memberships(
            &http.get_text(&format!("{BASE}/committee-membership-current.yaml"))?,
        )?,
    })
}

fn norm(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .filter(|c| c.is_alphabetic() || c.is_whitespace())
        .collect()
}

/// Match a filer name (and optional House `StateDst` like `CA11`) to a
/// politician. Requires a last-name match; disambiguates by state, then by
/// first name.
pub fn match_politician<'a>(
    pols: &'a [Politician],
    chamber: &str,
    name: &str,
    state_district: Option<&str>,
) -> Option<&'a Politician> {
    let n = norm(name);
    let words: Vec<&str> = n.split_whitespace().collect();
    let state = state_district
        .filter(|s| s.len() >= 2)
        .and_then(|s| s.get(..2))
        .map(str::to_uppercase);
    let mut cands: Vec<&Politician> = pols
        .iter()
        .filter(|p| p.chamber == chamber)
        .filter(|p| {
            let last = norm(&p.last_name);
            !last.is_empty()
                && n.contains(&last)
                && last.split_whitespace().all(|w| words.contains(&w))
        })
        .collect();
    if let Some(st) = &state {
        cands.retain(|p| &p.state == st);
    }
    if cands.len() > 1 {
        let by_first: Vec<_> = cands
            .iter()
            .copied()
            .filter(|p| {
                words.first().is_some_and(|w| {
                    norm(&p.first_name).starts_with(w) || w.starts_with(&norm(&p.first_name))
                })
            })
            .collect();
        if !by_first.is_empty() {
            cands = by_first;
        }
    }
    (cands.len() == 1).then(|| cands[0])
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEG: &str = "
- id: {bioguide: P000197}
  name: {first: Nancy, last: Pelosi, official_full: Nancy Pelosi}
  terms:
  - {type: rep, state: CA, district: 12, party: Democrat}
  - {type: rep, state: CA, district: 11, party: Democrat}
- id: {bioguide: T000278}
  name: {first: Tommy, last: Tuberville}
  terms:
  - {type: sen, state: AL, party: Republican}
- id: {bioguide: S000001}
  name: {first: Adam, last: Smith}
  terms:
  - {type: rep, state: WA, district: 9, party: Democrat}
- id: {bioguide: S000002}
  name: {first: Jason, last: Smith}
  terms:
  - {type: rep, state: MO, district: 8, party: Republican}
";

    #[test]
    fn legislators_and_matching() {
        let p = parse_legislators(LEG).unwrap();
        assert_eq!(p[0].district, Some(11));
        assert_eq!(p[1].chamber, "senate");
        assert_eq!(p[1].full_name, "Tommy Tuberville");
        assert_eq!(
            match_politician(&p, "house", "Hon. Nancy Pelosi", Some("CA11"))
                .unwrap()
                .bioguide_id,
            "P000197"
        );
        assert_eq!(
            match_politician(&p, "senate", "Thomas H Tuberville", None)
                .unwrap()
                .bioguide_id,
            "T000278"
        );
        assert_eq!(
            match_politician(&p, "house", "Jason Smith", None)
                .unwrap()
                .bioguide_id,
            "S000002"
        );
        assert_eq!(
            match_politician(&p, "house", "Adam Smith", Some("WA09"))
                .unwrap()
                .bioguide_id,
            "S000001"
        );
        assert!(match_politician(&p, "house", "Bob Smith", None).is_none());
        assert!(match_politician(&p, "senate", "Nancy Pelosi", None).is_none());
        // Non-ASCII state/district must not panic.
        assert!(match_politician(&p, "house", "Nancy Pelosi", Some("é1")).is_none());
    }

    #[test]
    fn committees_and_memberships() {
        let c = parse_committees(
            "- type: senate\n  name: Senate Committee on Agriculture\n  thomas_id: SSAF\n  subcommittees:\n  - {name: Rural Development, thomas_id: '13'}\n",
        )
        .unwrap();
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].code, "SSAF");
        assert_eq!(c[1].code, "SSAF13");
        assert_eq!(c[1].parent_code.as_deref(), Some("SSAF"));

        let m = parse_memberships(
            "SSAF:\n- {name: A, party: majority, rank: 1, title: Chairman, bioguide: B1}\n- {name: B, party: minority, rank: 1, title: Ranking Member, bioguide: B2}\n- {name: C, party: majority, rank: 2, title: Vice Chair, bioguide: B3}\n- {name: D, party: majority, rank: 3, bioguide: B4}\n",
        )
        .unwrap();
        let get = |id: &str| m.iter().find(|x| x.bioguide_id == id).unwrap();
        assert!(get("B1").is_leader && !get("B1").is_ranking);
        assert!(!get("B2").is_leader && get("B2").is_ranking);
        assert!(!get("B3").is_leader);
        assert!(!get("B4").is_leader && get("B4").title.is_none());
    }

    #[test]
    fn chair_titles() {
        for t in ["Chair", "Chairman", "Chairwoman", "Cochairman"] {
            assert!(is_chair_title(t), "{t}");
        }
        for t in [
            "Vice Chair",
            "Vice Chairman",
            "Ranking Member",
            "Ex Officio",
        ] {
            assert!(!is_chair_title(t), "{t}");
        }
    }
}
