//! `engraph gain`: the savings report and its breakdowns.
//!
//! Every breakdown is one [`Section`]: it knows how to fetch its data and how
//! to render it as JSON, CSV, or text. Adding a report means adding one enum
//! arm instead of editing three format branches.

use crate::cli::GainFormat;
use crate::output::{
    csv_line, print_filter_gain_table, print_gain_summary, print_gain_table, print_graph,
    print_history, print_index_table, print_reads, print_scope_table, print_source_table,
    print_time_table,
};
use anyhow::Result;
use engraph_core::db;
use engraph_core::telemetry::{
    self, FilterGainRow, GainRow, HistoryRow, IndexRow, ReadsReport, Scope, ScopeRow, TimeBucket,
    TimeRow,
};

/// Which breakdown sections `engraph gain` should emit. `--all` is expanded into
/// the relevant flags by the caller; the default (every field false / None) is a
/// summary plus the per-`(kind, feature)` table.
pub(crate) struct GainOpts {
    pub(crate) by_filter: bool,
    pub(crate) by_project: bool,
    pub(crate) by_session: bool,
    pub(crate) daily: bool,
    pub(crate) weekly: bool,
    pub(crate) monthly: bool,
    pub(crate) reads: bool,
    pub(crate) index: bool,
    pub(crate) graph: bool,
    pub(crate) history: Option<usize>,
}

impl GainOpts {
    /// The requested sections, in render order. No breakdown requested → the
    /// default `(kind, feature)` table.
    fn selected(&self) -> Vec<Section> {
        if self.is_default() {
            return vec![Section::KindFeature];
        }
        let mut out = Vec::new();
        let mut push = |on: bool, s: Section| {
            if on {
                out.push(s);
            }
        };
        push(self.by_filter, Section::Filter);
        push(self.by_project, Section::Project);
        push(self.by_session, Section::Session);
        push(self.daily, Section::Daily);
        push(self.weekly, Section::Weekly);
        push(self.monthly, Section::Monthly);
        push(self.reads, Section::Reads);
        push(self.index, Section::Index);
        push(self.graph, Section::Graph);
        if let Some(n) = self.history {
            out.push(Section::History(n));
        }
        out
    }

    /// No breakdown requested.
    fn is_default(&self) -> bool {
        !self.by_filter
            && !self.by_project
            && !self.by_session
            && !self.daily
            && !self.weekly
            && !self.monthly
            && !self.reads
            && !self.index
            && !self.graph
            && self.history.is_none()
    }
}

const GRAPH_DAYS: i64 = 30;

/// One breakdown of the report.
#[derive(Clone, Copy)]
enum Section {
    KindFeature,
    Filter,
    Project,
    Session,
    Daily,
    Weekly,
    Monthly,
    Reads,
    Index,
    Graph,
    History(usize),
}

/// The fetched rows of one [`Section`]. Each variant pairs with its section.
enum SectionData {
    KindFeature(Vec<GainRow>),
    Filter(Vec<FilterGainRow>),
    Scope(Vec<ScopeRow>),
    Time(Vec<TimeRow>),
    Reads(ReadsReport),
    Index(Vec<IndexRow>),
    Graph(Vec<(String, i64)>),
    History(Vec<HistoryRow>),
}

impl Section {
    fn fetch(self, conn: &db::PooledConn) -> Result<SectionData> {
        Ok(match self {
            Self::KindFeature => SectionData::KindFeature(telemetry::gain_report(conn)?),
            Self::Filter => SectionData::Filter(telemetry::gain_report_by_filter(conn)?),
            Self::Project => SectionData::Scope(telemetry::gain_by_scope(conn, Scope::Project)?),
            Self::Session => SectionData::Scope(telemetry::gain_by_scope(conn, Scope::Session)?),
            Self::Daily => SectionData::Time(telemetry::gain_by_time(conn, TimeBucket::Daily)?),
            Self::Weekly => SectionData::Time(telemetry::gain_by_time(conn, TimeBucket::Weekly)?),
            Self::Monthly => SectionData::Time(telemetry::gain_by_time(conn, TimeBucket::Monthly)?),
            Self::Reads => SectionData::Reads(telemetry::gain_reads(conn)?),
            Self::Index => SectionData::Index(telemetry::gain_index(conn)?),
            Self::Graph => SectionData::Graph(telemetry::gain_daily_series(conn, GRAPH_DAYS)?),
            Self::History(n) => SectionData::History(telemetry::gain_history(conn, n.max(1))?),
        })
    }

    /// The JSON key of this section.
    fn json_key(self) -> &'static str {
        match self {
            Self::KindFeature => "by_kind_feature",
            Self::Filter => "by_filter",
            Self::Project => "by_project",
            Self::Session => "by_session",
            Self::Daily => "daily",
            Self::Weekly => "weekly",
            Self::Monthly => "monthly",
            Self::Reads => "reads",
            Self::Index => "index",
            Self::Graph => "graph",
            Self::History(_) => "history",
        }
    }

    /// The CSV `section` column; `None` for sections the CSV never carries
    /// (the default table, the graph, and the history list).
    fn csv_key(self) -> Option<&'static str> {
        match self {
            Self::KindFeature | Self::Graph | Self::History(_) => None,
            Self::Filter => Some("by_filter"),
            Self::Project => Some("by_project"),
            Self::Session => Some("by_session"),
            Self::Daily => Some("daily"),
            Self::Weekly => Some("weekly"),
            Self::Monthly => Some("monthly"),
            Self::Reads => Some("reads"),
            Self::Index => Some("index"),
        }
    }

    fn to_csv(self, data: &SectionData) -> Vec<String> {
        let n = |v: i64| v.to_string();
        let p = |v: f64| format!("{v:.1}");
        let Some(key) = self.csv_key() else {
            return Vec::new();
        };
        match data {
            SectionData::Filter(rows) => rows
                .iter()
                .map(|r| {
                    let pct = if r.input_tokens > 0 {
                        r.saved_tokens as f64 / r.input_tokens as f64 * 100.0
                    } else {
                        0.0
                    };
                    csv_line(&[
                        key,
                        &r.filter_id,
                        &n(r.count),
                        &n(r.input_tokens),
                        &n(r.output_tokens),
                        &n(r.saved_tokens),
                        &p(pct),
                    ])
                })
                .collect(),
            SectionData::Scope(rows) => rows
                .iter()
                .map(|r| {
                    csv_line(&[
                        key,
                        &r.scope,
                        &n(r.count),
                        &n(r.input_tokens),
                        &n(r.output_tokens),
                        &n(r.saved_tokens),
                        &p(r.save_pct),
                    ])
                })
                .collect(),
            SectionData::Time(rows) => rows
                .iter()
                .map(|r| {
                    csv_line(&[
                        key,
                        &r.bucket,
                        &n(r.count),
                        &n(r.input_tokens),
                        &n(r.output_tokens),
                        &n(r.saved_tokens),
                        &p(r.save_pct),
                    ])
                })
                .collect(),
            // Reads are not savings: only count and tokens (in `input_tk`).
            SectionData::Reads(r) => [
                ("all", r.reads, r.read_tokens),
                ("repeat", r.repeat_reads, r.repeat_tokens),
                ("new_range", r.new_range_reads, r.new_range_tokens),
            ]
            .into_iter()
            .map(|(k, count, tokens)| csv_line(&[key, k, &n(count), &n(tokens), "", "", ""]))
            .collect(),
            // Index runs are not savings: runs and SCIP bytes (in `input_tk`).
            // The CSV has no time column; time is in text and JSON.
            SectionData::Index(rows) => rows
                .iter()
                .map(|r| csv_line(&[key, &r.filter_id, &n(r.runs), &n(r.scip_bytes), "", "", ""]))
                .collect(),
            _ => Vec::new(),
        }
    }

    fn to_text(self, data: &SectionData) {
        match data {
            SectionData::KindFeature(rows) => print_gain_table(rows),
            SectionData::Filter(rows) => {
                println!("\nby filter");
                print_filter_gain_table(rows);
            }
            SectionData::Scope(rows) => print_scope_table(
                rows,
                match self {
                    Self::Session => "session",
                    _ => "project",
                },
            ),
            SectionData::Time(rows) => print_time_table(
                rows,
                match self {
                    Self::Daily => TimeBucket::Daily.label(),
                    Self::Weekly => TimeBucket::Weekly.label(),
                    _ => TimeBucket::Monthly.label(),
                },
            ),
            SectionData::Reads(r) => print_reads(r),
            SectionData::Index(rows) => print_index_table(rows),
            SectionData::Graph(rows) => print_graph(rows, GRAPH_DAYS),
            SectionData::History(rows) => print_history(rows),
        }
    }
}

pub(crate) fn run(conn: &db::PooledConn, fmt: GainFormat, opts: GainOpts) -> Result<()> {
    let summary = telemetry::gain_summary(conn)?;
    // Always computed: the headline answer to "where do the savings come from".
    let by_source = telemetry::gain_by_source(conn)?;
    let sections: Vec<(Section, SectionData)> = opts
        .selected()
        .into_iter()
        .map(|s| Ok((s, s.fetch(conn)?)))
        .collect::<Result<_>>()?;

    match fmt {
        GainFormat::Json => {
            let mut obj = serde_json::Map::new();
            obj.insert("summary".into(), serde_json::to_value(&summary)?);
            obj.insert("by_source".into(), serde_json::to_value(&by_source)?);
            for (section, data) in &sections {
                let value = match data {
                    SectionData::KindFeature(r) => serde_json::to_value(r)?,
                    SectionData::Filter(r) => serde_json::to_value(r)?,
                    SectionData::Scope(r) => serde_json::to_value(r)?,
                    SectionData::Time(r) => serde_json::to_value(r)?,
                    SectionData::Reads(r) => serde_json::to_value(r)?,
                    SectionData::Index(r) => serde_json::to_value(r)?,
                    SectionData::Graph(r) => serde_json::to_value(r)?,
                    SectionData::History(r) => serde_json::to_value(r)?,
                };
                obj.insert(section.json_key().into(), value);
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::Value::Object(obj))?
            );
        }
        GainFormat::Csv => {
            println!(
                "{}",
                csv_line(&[
                    "section",
                    "key",
                    "count",
                    "input_tk",
                    "output_tk",
                    "saved_tk",
                    "save%"
                ])
            );
            let n = |v: i64| v.to_string();
            println!(
                "{}",
                csv_line(&[
                    "summary",
                    "",
                    &n(summary.commands),
                    &n(summary.input_tokens),
                    &n(summary.output_tokens),
                    &n(summary.saved_tokens),
                    &format!("{:.1}", summary.save_pct),
                ])
            );
            for r in &by_source {
                println!(
                    "{}",
                    csv_line(&[
                        "by_source",
                        &r.source,
                        &n(r.count),
                        &n(r.input_tokens),
                        &n(r.output_tokens),
                        &n(r.saved_tokens),
                        &format!("{:.1}", r.save_pct),
                    ])
                );
            }
            for (section, data) in &sections {
                for line in section.to_csv(data) {
                    println!("{line}");
                }
            }
        }
        GainFormat::Text => {
            print_gain_summary(&summary);
            print_source_table(&by_source);
            for (section, data) in &sections {
                section.to_text(data);
            }
        }
    }
    Ok(())
}
