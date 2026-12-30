//! Strict Herdr listing records shared by display and admission readers.

/// Which Herdr listing [`parse_herdr_listing`] reads: its argv words name
/// it in error text, and its plural is the `result` key holding the records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HerdrListing {
    /// `herdr agent list`, records under `result.agents`.
    Agents,
    /// `herdr pane list`, records under `result.panes`.
    Panes,
}

impl HerdrListing {
    fn label(self) -> &'static str {
        match self {
            Self::Agents => "agent list",
            Self::Panes => "pane list",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::Agents => "agents",
            Self::Panes => "panes",
        }
    }
}

/// Which records of a listing must carry a string `cwd`: the ones whose
/// working directory the caller decides something from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NeedsCwd {
    /// The caller never reads `cwd` (the board, `status`).
    Never,
    /// Every record (dispatch placement: "is this pane inside the
    /// project?").
    Always,
    /// Only a record with no non-empty string `name` (`workers`: a named
    /// agent is placed by its name, a nameless one by its `cwd`).
    WhenUnnamed,
}

/// One record of a listing [`parse_herdr_listing`] accepted. Only
/// `pane_id` (and `cwd`, when [`NeedsCwd`] asks for it) is checked; the
/// other fields are `None` when absent or not a string.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HerdrRecord {
    pub pane_id: String,
    pub name: Option<String>,
    pub agent_status: Option<String>,
    pub cwd: Option<String>,
    pub foreground_cwd: Option<String>,
    /// A pane's own label. Agent records carry none.
    pub label: Option<String>,
    pub workspace_id: Option<String>,
}

/// The fields of one record, or `None` without a string `pane_id`.
fn read_record(record: &serde_json::Value) -> Option<HerdrRecord> {
    let text = |field: &str| {
        record
            .get(field)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    };
    Some(HerdrRecord {
        pane_id: text("pane_id")?,
        name: text("name"),
        agent_status: text("agent_status"),
        cwd: text("cwd"),
        foreground_cwd: text("foreground_cwd"),
        label: text("label"),
        workspace_id: text("workspace_id"),
    })
}

/// The one reader for a Herdr agent or pane listing's stdout, shared by
/// the board, `status`, `workers`, dispatch placement, rename and capacity so none of them
/// reads a malformed reply as an empty roster. `Err` says why: stdout is
/// not JSON, has no `result` object, or no `result.<key>` array; a record
/// is not an object or has no string `pane_id`; or a record `needs_cwd`
/// covers has no string `cwd`. Only an explicit empty array is "no
/// agents"/"no panes".
pub fn parse_herdr_listing(
    stdout: &str,
    listing: HerdrListing,
    needs_cwd: NeedsCwd,
) -> Result<Vec<HerdrRecord>, String> {
    let label = listing.label();
    let key = listing.key();
    let value = serde_json::from_str::<serde_json::Value>(stdout.trim())
        .map_err(|_| format!("herdr {label} did not print valid JSON"))?;
    let result = value
        .get("result")
        .filter(|result| result.as_object().is_some())
        .ok_or_else(|| format!("herdr {label}'s reply had no \"result\" object"))?;
    let records = result
        .get(key)
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| format!("herdr {label}'s reply had no \"{key}\" array"))?;
    records
        .iter()
        .enumerate()
        .map(|(index, record)| {
            if record.as_object().is_none() {
                return Err(format!("herdr {label}'s {key}[{index}] is not an object"));
            }
            let read = read_record(record).ok_or_else(|| {
                format!("herdr {label}'s {key}[{index}] has no string \"pane_id\"")
            })?;
            let needed = match needs_cwd {
                NeedsCwd::Never => false,
                NeedsCwd::Always => true,
                NeedsCwd::WhenUnnamed => read.name.as_deref().is_none_or(str::is_empty),
            };
            if needed && read.cwd.is_none() {
                return Err(format!(
                    "herdr {label}'s {key}[{index}] has no string \"cwd\""
                ));
            }
            Ok(read)
        })
        .collect()
}

/// The panes of a `herdr pane list` reply that can be read: a bad record is
/// left out, and a reply of another shape has none. Only for a caller to whom
/// "no such pane" is a safe answer; everybody else needs
/// [`parse_herdr_listing`], which tells the two apart.
pub fn readable_panes(stdout: &str) -> Vec<HerdrRecord> {
    serde_json::from_str::<serde_json::Value>(stdout.trim())
        .ok()
        .as_ref()
        .and_then(|reply| {
            reply
                .get("result")?
                .get(HerdrListing::Panes.key())?
                .as_array()
        })
        .into_iter()
        .flatten()
        .filter_map(read_record)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The board reads no `cwd`, so a record without one (as several
    /// conformance transcripts send) stays readable there; a caller that
    /// decides from it asks for it and gets a named refusal instead.
    #[test]
    fn parse_herdr_listing_requires_cwd_only_where_the_caller_reads_it() {
        let missing = r#"herdr agent list's agents[0] has no string "cwd""#.to_string();
        let named = r#"{"result":{"agents":[{"pane_id":"w1:p1","name":"a"}]}}"#;
        let records = parse_herdr_listing(named, HerdrListing::Agents, NeedsCwd::Never).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].pane_id, "w1:p1");
        assert_eq!(records[0].cwd, None);
        assert!(parse_herdr_listing(named, HerdrListing::Agents, NeedsCwd::WhenUnnamed).is_ok());
        assert_eq!(
            parse_herdr_listing(named, HerdrListing::Agents, NeedsCwd::Always),
            Err(missing.clone())
        );
        for unnamed in [
            r#"{"result":{"agents":[{"pane_id":"w1:p1"}]}}"#,
            r#"{"result":{"agents":[{"pane_id":"w1:p1","name":""}]}}"#,
            r#"{"result":{"agents":[{"pane_id":"w1:p1","name":"","cwd":3}]}}"#,
        ] {
            assert!(parse_herdr_listing(unnamed, HerdrListing::Agents, NeedsCwd::Never).is_ok());
            assert_eq!(
                parse_herdr_listing(unnamed, HerdrListing::Agents, NeedsCwd::WhenUnnamed),
                Err(missing.clone()),
                "{unnamed}"
            );
        }
        let numeric = r#"{"result":{"panes":[{"pane_id":"w1:p1","cwd":3}]}}"#;
        assert_eq!(
            parse_herdr_listing(numeric, HerdrListing::Panes, NeedsCwd::Always),
            Err(r#"herdr pane list's panes[0] has no string "cwd""#.to_string())
        );
        assert_eq!(
            parse_herdr_listing(
                r#"{"result":{"panes":[]}}"#,
                HerdrListing::Panes,
                NeedsCwd::Always
            ),
            Ok(Vec::new())
        );
        assert_eq!(
            parse_herdr_listing("not json", HerdrListing::Agents, NeedsCwd::Never),
            Err("herdr agent list did not print valid JSON".to_string())
        );
        assert_eq!(
            parse_herdr_listing(r#"{"result":[]}"#, HerdrListing::Agents, NeedsCwd::Never),
            Err(r#"herdr agent list's reply had no "result" object"#.to_string())
        );
    }

    #[test]
    fn readable_panes_leaves_out_only_the_bad_records() {
        let panes = readable_panes(
            r#"{"result":{"panes":[7,{"label":"a"},{"pane_id":null},
                {"pane_id":"w1:p2","label":"b","workspace_id":"w1"},{"pane_id":"w1:p3"}]}}"#,
        );
        assert_eq!(panes.len(), 2, "{panes:?}");
        assert_eq!(panes[0].pane_id, "w1:p2");
        assert_eq!(panes[0].label.as_deref(), Some("b"));
        assert_eq!(panes[0].workspace_id.as_deref(), Some("w1"));
        assert_eq!(panes[1].workspace_id, None);
        for reply in [
            "",
            "not json",
            "[]",
            r#"{"result":{"panes":["#,
            r#"{"result":{"panes":{}}}"#,
            r#"{"panes":[{"pane_id":"w1:p1"}]}"#,
        ] {
            assert_eq!(readable_panes(reply), Vec::new(), "{reply}");
        }
    }
}
