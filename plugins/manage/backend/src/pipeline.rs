//! A request's way to its hold: arrived → assessed (the model tags it) → planned (one task, the
//! request in its own words; the manager's model plans nothing) → validated, then into a package
//! ([`crate::packages`]). It runs as a background task, so `manage.request.create` answers at
//! once. Every question of meaning is one call to the chat flow (`chatflow-manage`), which answers
//! when the model has; everything else here is code.
//!
//! A run goes on from the request's stage, so it can be taken up again after a restart or after a
//! plugin it needs came back. A newer run of the same request (the person said more) replaces an
//! older one, which stops at its next step.

use crate::service::{Manager, retitle};
use crate::store::{PlanRec, ReqRec};
use crate::packages;
use cc_protocol::RpcError;
use cc_protocol::contracts::charter::{self, Charter, Rule};
use cc_protocol::contracts::manage::{
    AssessParams, AssessedParams, Plan, Point, Question, Repo, Tier, ended, flow, kinds, stage,
};
use cc_protocol::contracts::now_ms;
use cc_protocol::contracts::standard;
use serde_json::json;
use std::sync::Arc;

/// The id a clarify question about a plan's point begins with (`point-3`).
const POINT_QUESTION: &str = "point-";

/// What a repository's charter gives the model. Empty when there is no charter (yet).
#[derive(Debug, Clone, Default)]
pub struct CharterView {
    /// What the app is and what it must never become.
    pub identity: String,
    /// Laws and constraints, one line each.
    pub rules: Vec<String>,
    /// The laws alone.
    pub laws: Vec<String>,
    pub version: String,
    pub digest: String,
}

fn rule_line(rule: &Rule) -> String {
    format!("{}: {}", rule.id, rule.text)
}

/// The charter of a repository. A missing charter (or charter plugin) is tolerated: the work goes
/// on without its lines.
pub async fn charter_of(manager: &Manager, repo: &str) -> CharterView {
    let charter: Charter = match manager.peer(charter::methods::GET, json!({"repo": repo})).await {
        Ok(charter) => charter,
        Err(error) => {
            tracing::info!(repo, code = %error.code, error = %error.message, "no charter for this repository; going on without one");
            return CharterView::default();
        }
    };
    let mut identity = charter.identity.what.trim().to_owned();
    if !charter.identity.who_for.trim().is_empty() {
        identity.push_str(&format!("\nFor: {}", charter.identity.who_for.trim()));
    }
    if !charter.identity.never.is_empty() {
        identity.push_str(&format!("\nIt must never become: {}", charter.identity.never.join("; ")));
    }
    let all = || charter.rules.iter().chain(charter.standard.iter());
    CharterView {
        identity,
        rules: all().filter(|rule| rule.level == charter::level::LAW || rule.level == charter::level::CONSTRAINT).map(rule_line).collect(),
        laws: all().filter(|rule| rule.level == charter::level::LAW).map(rule_line).collect(),
        version: charter.version,
        digest: charter.digest,
    }
}

/// The charter's laws and constraints for these paths, one line each (none when it is missing).
pub async fn rules_for(manager: &Manager, repo: &str, paths: &[String]) -> Vec<String> {
    #[derive(serde::Deserialize)]
    struct Rules {
        #[serde(default)]
        rules: Vec<Rule>,
    }
    let params = charter::RulesForParams { repo: repo.to_owned(), paths: paths.to_vec(), levels: Vec::new() };
    match manager.peer::<Rules>(charter::methods::RULES_FOR, json!(params)).await {
        Ok(answer) => answer.rules.iter().map(rule_line).collect(),
        Err(error) => {
            tracing::info!(repo, code = %error.code, "no charter rules for these paths");
            Vec::new()
        }
    }
}

/// The repository's name in the standard: its `software` id, or its own id.
pub fn member_of(repo: &Repo) -> String {
    if repo.software.is_empty() { repo.id.clone() } else { repo.software.clone() }
}

/// Which of these paths are standard files, as the standard plugin says.
pub async fn standard_touches(manager: &Manager, repo: &Repo, paths: &[String]) -> Result<Vec<String>, RpcError> {
    #[derive(serde::Deserialize)]
    struct Paths {
        #[serde(default)]
        paths: Vec<String>,
    }
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let params = standard::DiffParams { member: member_of(repo), paths: paths.to_vec() };
    Ok(manager.peer::<Paths>(standard::methods::TOUCHES, json!(params)).await?.paths)
}

/// How the builder works on a request, from the tag the assessment gave it: `fix` (straight to
/// the failing place), `redesign` (the builder plans it in full) or `change` (the builder plans
/// as much as the change needs). The manager's model plans none of them. `architecture` is the tag a redesign had before; any other tag is a change.
pub fn work_of(kind: &str) -> &'static str {
    match kind {
        "fix" => "fix",
        "redesign" | "architecture" => "redesign",
        _ => "change",
    }
}

/// The tier is the stricter of the model's and the floor; urgent only for a fix that is not major, unless the person set the switch themselves (a major change is
/// never urgent: it asks at once instead).
pub fn settle_urgent(rec: &mut ReqRec) {
    rec.r.tier = rec.tier_model.max(rec.r.tier_floor);
    let proposed = rec.urgent_model && rec.r.kind == "fix";
    rec.r.urgent = rec.urgent_person.unwrap_or(proposed) && rec.r.tier != Tier::Major;
}

/// The parts (plugins, `frame`, `protocol` ...) a plan's scopes name.
fn parts_of(points: &[Point]) -> Vec<String> {
    let mut out: Vec<String> = points
        .iter()
        .flat_map(|point| point.touches.iter())
        .filter_map(|touch| {
            let mut names = touch.split('/').filter(|name| !name.is_empty() && *name != ".");
            match (names.next(), names.next()) {
                (Some("plugins"), Some(plugin)) => Some(plugin.to_owned()),
                (Some(first), _) => Some(first.to_owned()),
                _ => None,
            }
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// A text with its blanks made single, in lower case: how a quoted sentence is looked for.
fn plain(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

async fn stage_entry(manager: &Manager, session: &str, stage_now: &str) {
    let text = manager.t(&format!("stage_{stage_now}"), &[]);
    manager.entry(session, kinds::STAGE, json!({"stage": stage_now, "text": text})).await;
}

/// Start (or start again) a request's run from the stage it is at.
pub fn spawn(manager: &Arc<Manager>, id: &str) {
    let run = manager.next_run(id);
    let (manager, id) = (manager.clone(), id.to_owned());
    tokio::spawn(async move { go(&manager, &id, run).await });
}

async fn go(manager: &Arc<Manager>, id: &str, run: u64) {
    loop {
        if !manager.is_current(id, run) {
            return;
        }
        let Ok(rec) = manager.request(id) else { return };
        if !rec.r.ended_as.is_empty() {
            return;
        }
        let on = match rec.r.stage.as_str() {
            // A failure an app reported is matched as it arrives, before it is read: many reports
            // of one failure come at once, and each would otherwise be read and planned first.
            stage::ARRIVED if !rec.r.fingerprint.is_empty() => match packages::merge_same(manager, &rec).await {
                Ok(true) | Err(()) => false,
                Ok(false) => manager.is_current(id, run) && assess(manager, &rec, run).await,
            },
            stage::ARRIVED => assess(manager, &rec, run).await,
            // A report was matched when it arrived.
            stage::ASSESSED if !rec.r.fingerprint.is_empty() => plan(manager, &rec, run).await,
            stage::ASSESSED => match packages::merge_same(manager, &rec).await {
                // It was merged into an older request, or the chat flow did not answer.
                Ok(true) | Err(()) => false,
                Ok(false) => manager.is_current(id, run) && plan(manager, &rec, run).await,
            },
            stage::PLANNED => finish(manager, id, run).await,
            stage::VALIDATED => {
                packages::place(manager, id).await;
                false
            }
            _ => false,
        };
        if !on {
            return;
        }
    }
}

/// The person wrote more before the build: the text joins the request (when `add`), the package
/// it was in is formed again without it, and it is assessed again. The next plan is a new version.
pub fn again(manager: &Arc<Manager>, id: &str, text: &str, add: bool) {
    packages::take_out(manager, id);
    let updated = manager.store.update_request(id, |rec| {
        if add && !text.is_empty() {
            rec.r.text = format!("{}\n\n{}", rec.r.text.trim_end(), text);
            if !rec.r.fingerprint.is_empty() {
                rec.added = format!("{}\n\n{}", rec.added.trim_end(), text).trim().to_owned();
            }
        }
        rec.plan_note = text.to_owned();
        rec.r.questions.clear();
    });
    manager.store.set_stage(id, stage::ARRIVED);
    if let Some(rec) = updated {
        manager.changed("request", id, &rec.r.repo);
    }
    spawn(manager, id);
}

/// A reason as a sentence: its first letter a capital, a full stop at the end.
pub fn sentence(text: &str) -> String {
    let text = text.trim();
    let mut chars = text.chars();
    let Some(first) = chars.next() else { return String::new() };
    let mut out: String = first.to_uppercase().chain(chars).collect();
    if !out.ends_with(['.', '!', '?']) {
        out.push('.');
    }
    out
}

/// End a request as declined, with the reason in its thread and its ledger. `by`: you | model.
pub async fn decline(manager: &Arc<Manager>, id: &str, reason: &str, by: &str) {
    manager.next_run(id);
    let Some(rec) = manager.store.update_request(id, |rec| {
        rec.r.ended_as = ended::DECLINED.into();
        rec.r.ended_reason = reason.to_owned();
        rec.r.questions.clear();
    }) else {
        return;
    };
    manager.entry(&rec.r.session_id, kinds::STAGE, json!({"stage": ended::DECLINED, "text": manager.t("stage_declined", &[("reason", reason)])})).await;
    manager.line(&rec.r.session_id, &manager.t("line_declined", &[("reason", reason)])).await;
    crate::ledger::note(manager, &rec, "declined", &sentence(reason), by, "");
    manager.changed("request", id, &rec.r.repo);
}

// ---- assess ------------------------------------------------------------------------------------

async fn assess(manager: &Arc<Manager>, rec: &ReqRec, run: u64) -> bool {
    let id = rec.r.id.as_str();
    let session = rec.r.session_id.clone();
    let Ok(repo) = manager.repo(&rec.r.repo) else { return false };
    let charter = charter_of(manager, &repo.repo.id).await;
    let params = AssessParams { session_id: session.clone(), request: id.to_owned(), text: rec.r.text.clone(), repo_name: repo.repo.name.clone(), identity: charter.identity };
    let answer: AssessedParams = match manager.peer(flow::ASSESS, json!(params)).await {
        Ok(answer) => answer,
        Err(error) => {
            manager.unavailable(&format!("request:{id}"), flow::ASSESS, &[session], &error).await;
            return false;
        }
    };
    manager.settled(&format!("request:{id}"));
    if !manager.is_current(id, run) {
        return false;
    }
    if !answer.actionable {
        let mut questions = answer.questions;
        if questions.is_empty() {
            questions.push(Question { id: "what".into(), text: manager.t("clarify_what", &[]), ..Question::default() });
        }
        for (index, question) in questions.iter_mut().enumerate() {
            // An id of ours would be read as an answer about a plan's point.
            if question.id.is_empty() || question.id.starts_with(POINT_QUESTION) {
                question.id = format!("q{}", index + 1);
            }
            question.answer.clear();
        }
        // Nobody waits on a form: the questions are written down and the plan is made from what
        // the request says. The person can add to it in the chat at any time.
        let asked: Vec<String> = questions.iter().map(|question| question.text.clone()).collect();
        manager.note(&session, &manager.t("note_open_questions", &[("questions", &asked.join(" "))])).await;
    }
    // A request an app reported (it declares the failure's fingerprint) is a failure happening in
    // a released app: a fix, and urgent. Its text says what went wrong, not what the fix changes,
    // so a sentence of the report never makes it major; only what a person wrote to it since can.
    let reported = !rec.r.fingerprint.is_empty();
    // The model's sentence for "urgent" must be in the request; one that is not counts as no.
    let quoted = !answer.urgent_because.trim().is_empty() && plain(&rec.r.text).contains(&plain(&answer.urgent_because));
    // Major stops and asks a person, so it needs its sentence in the request too; without one the
    // model's major counts as minor.
    let major_source = if reported { rec.added.as_str() } else { rec.r.text.as_str() };
    let major = answer.tier == Tier::Major && !answer.major_because.trim().is_empty() && plain(major_source).contains(&plain(&answer.major_because));
    let tier_model = if answer.tier == Tier::Major && !major { Tier::Minor } else { answer.tier };
    let tier_because = if major { answer.major_because.trim().to_owned() } else if reported { manager.t("because_reported", &[]) } else { answer.because.trim().to_owned() };
    let tier_because = tier_because.as_str();
    let (kind, urgent_model, urgent_because) = if reported {
        // Urgent only when the app declared that its process crashed; any other failure waits in
        // the hold like other work, so related fixes are built together. A person can still
        // make it urgent.
        if rec.crashed { ("fix".to_owned(), true, manager.t("urgent_reported", &[])) } else { ("fix".to_owned(), false, String::new()) }
    } else {
        (answer.kind.trim().to_lowercase(), answer.urgent && quoted, if quoted { answer.urgent_because.trim().to_owned() } else { String::new() })
    };
    let new_title = (rec.title_auto && !answer.title.trim().is_empty()).then(|| answer.title.trim().to_owned());
    let model_reason = manager.t("reason_model", &[("tier", tier_model.as_str()), ("because", tier_because)]);
    let floor_reason = manager.t("reason_no_plan", &[]);
    let Some(updated) = manager.store.update_request(id, |rec| {
        rec.r.kind = kind.clone();
        rec.r.surface = answer.surface.clone();
        rec.tier_model = tier_model;
        rec.because = tier_because.to_owned();
        // Before there is a plan there are no paths to judge by: the floor is safe.
        rec.r.tier_floor = Tier::Safe;
        rec.urgent_model = urgent_model;
        rec.r.urgent_because = urgent_because.clone();
        rec.r.tier_reasons = vec![model_reason.clone(), floor_reason.clone()];
        rec.r.questions.clear();
        if let Some(title) = &new_title {
            rec.r.title = title.clone();
            rec.title_auto = false;
        }
        settle_urgent(rec);
    }) else {
        return false;
    };
    if let Some(title) = &new_title {
        retitle(manager, &session, title).await;
    }
    manager.store.set_stage(id, stage::ASSESSED);
    let r = &updated.r;
    manager
        .entry(
            &session,
            kinds::ASSESSMENT,
            json!({
                "kind": r.kind, "tier": r.tier, "tier_floor": r.tier_floor, "reasons": r.tier_reasons, "surface": r.surface,
                "urgent": r.urgent, "urgent_because": r.urgent_because, "because": updated.because, "parts": r.parts,
            }),
        )
        .await;
    let line = if r.urgent { manager.t("line_assessed_urgent", &[("kind", &r.kind), ("tier", r.tier.as_str())]) } else { manager.t("line_assessed", &[("kind", &r.kind), ("tier", r.tier.as_str())]) };
    manager.line(&session, &line).await;
    manager.changed("request", id, &rec.r.repo);
    true
}

// ---- plan --------------------------------------------------------------------------------------

async fn plan(manager: &Arc<Manager>, rec: &ReqRec, run: u64) -> bool {
    // The office model only classifies; it never plans. It plans without the code, and its plan
    // only led the builder astray (its "modify the logic" made the builder change sound code for
    // an error the main branch already filtered out). The builder's coding model finds it out.
    direct(manager, rec, work_of(&rec.r.kind), run).await
}

/// No request gets a plan from the manager's model: one task, the request as it came, with its
/// tag's instruction. A fix goes straight to the failing place; a change and a redesign are
/// planned by the builder from the request and the code. Nothing is validated: the task is kept.
async fn direct(manager: &Arc<Manager>, rec: &ReqRec, work: &str, run: u64) -> bool {
    let id = rec.r.id.as_str();
    let session = rec.r.session_id.clone();
    let line = manager.t(&format!("line_{work}_direct"), &[]);
    // What went wrong in an earlier try, when the request came back.
    let known: Vec<String> = [rec.plan_note.trim()].into_iter().filter(|note| !note.is_empty()).map(str::to_owned).collect();
    let point = Point {
        n: 1,
        title: rec.r.title.clone(),
        brief: manager.t(&format!("brief_{work}"), &[]),
        known,
        verdict: "keep".into(),
        verdict_reason: line.clone(),
        request: id.to_owned(),
        ..Point::default()
    };
    let version = manager.store.read(|data| data.plans.get(id).map(|plans| plans.len() as u32).unwrap_or(0)) + 1;
    let plan = Plan { version, goal: rec.r.title.clone(), points: vec![point], note: rec.plan_note.clone(), created_ms: now_ms(), ..Plan::default() };
    if !manager.is_current(id, run) {
        return false;
    }
    let seq = manager.entry(&session, kinds::PLAN, json!({"plan": plan})).await;
    manager.store.put_plan(id, PlanRec { plan, entry_seq: seq });
    manager.store.update_request(id, |rec| {
        rec.r.parts.clear();
        rec.plan_note.clear();
    });
    manager.store.set_stage(id, stage::PLANNED);
    manager.line(&session, &line).await;
    manager.changed("request", id, &rec.r.repo);
    finish(manager, id, run).await
}

/// The person answered the clarify form: the answers become part of the request, and it is
/// assessed again. (A question about a plan's point, from when the manager's model planned, is
/// dropped: the request is taken up again from its words.)
pub async fn answered(manager: &Arc<Manager>, rec: &ReqRec) {
    let said: Vec<String> = rec
        .r
        .questions
        .iter()
        .filter(|question| !question.id.starts_with(POINT_QUESTION))
        .map(|question| format!("{} {}", question.text, question.answer.join(", ")))
        .collect();
    again(manager, &rec.r.id, &said.join("\n"), !said.is_empty());
}

/// The request's one task is kept: the floor, then validated.
async fn finish(manager: &Arc<Manager>, id: &str, run: u64) -> bool {
    let Ok(rec) = manager.request(id) else { return false };
    let session = rec.r.session_id.clone();
    let kept = manager.store.read(|data| data.kept(id));
    if kept.is_empty() {
        decline(manager, id, &manager.t("declined_nothing", &[]), "model").await;
        return false;
    }
    manager.settled(&format!("request:{id}"));
    if !manager.is_current(id, run) {
        return false;
    }
    // The tier is the model's: how hard and how far-reaching the work is, never which folders it
    // touches.
    let parts = parts_of(&kept);
    let Some(updated) = manager.store.update_request(id, |rec| {
        rec.r.tier_floor = Tier::Safe;
        rec.r.tier_reasons = vec![manager.t("reason_model", &[("tier", rec.tier_model.as_str()), ("because", &rec.because)])];
        rec.r.parts = parts.clone();
        settle_urgent(rec);
    }) else {
        return false;
    };
    manager.store.set_stage(id, stage::VALIDATED);
    stage_entry(manager, &session, stage::VALIDATED).await;
    let cut = manager.store.read(|data| data.plan(id).map(|plan| plan.plan.points.len()).unwrap_or(0)).saturating_sub(kept.len());
    manager
        .line(&session, &manager.t("line_validated", &[("kept", &kept.len().to_string()), ("cut", &cut.to_string()), ("tier", updated.r.tier.as_str())]))
        .await;
    manager.changed("request", id, &rec.r.repo);
    true
}
