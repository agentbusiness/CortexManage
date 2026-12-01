//! Packages and the hold (docs/specs/02-HOLD-PACKAGES-RELEASE.md §1-3). Every validated request
//! goes into a package: a new one, or a held one of the same repository it belongs with. A package
//! waits out its hold (a clock per tier, nothing for urgent), then
//! builds, one package per repository at a time.

use crate::inbox::{self, NewAsk};
use crate::service::Manager;
use crate::store::{Data, ReqRec};
use crate::{job, pipeline, policy};
use cc_protocol::contracts::manage::{MatchAnswer, MatchParams, Package, PackageEditParams, Point, SameAnswer, SameCandidate, SameParams, flow, kinds, stage};
use cc_protocol::contracts::now_ms;
use cc_protocol::{RpcError, codes};
use serde_json::json;
use std::sync::Arc;

/// A kept point as the package's joined plan has it.
#[derive(Debug, Clone)]
pub struct Joined {
    /// Numbered within the package, its `depends_on` in the same numbers, its `request` set.
    pub point: Point,
    /// Its number in its own request's plan.
    pub origin: u32,
}

/// The joined plan of a package: its requests' kept points, each after what it depends on,
/// numbered 1..n. (Points of one request keep their order; requests keep theirs.)
pub fn joined(data: &Data, package: &Package) -> Vec<Joined> {
    let mut items: Vec<(String, Point)> = Vec::new();
    for request in &package.requests {
        for point in data.kept(request) {
            items.push((request.clone(), point));
        }
    }
    let position = |request: &str, n: u32| items.iter().position(|(owner, point)| owner == request && point.n == n);
    let needs: Vec<Vec<usize>> = items.iter().map(|(request, point)| point.depends_on.iter().filter_map(|n| position(request, *n)).collect()).collect();
    let mut order: Vec<usize> = Vec::with_capacity(items.len());
    let mut placed = vec![false; items.len()];
    while order.len() < items.len() {
        // The first point whose needs are all placed; in a circle of needs, simply the first left.
        let next = (0..items.len())
            .find(|index| !placed[*index] && needs[*index].iter().all(|need| placed[*need]))
            .or_else(|| (0..items.len()).find(|index| !placed[*index]));
        let Some(next) = next else { break };
        placed[next] = true;
        order.push(next);
    }
    let number = |index: usize| order.iter().position(|placed| *placed == index).map(|at| at as u32 + 1);
    order
        .iter()
        .enumerate()
        .map(|(at, index)| {
            let (request, point) = &items[*index];
            let mut joined = point.clone();
            joined.n = at as u32 + 1;
            joined.depends_on = needs[*index].iter().filter_map(|need| number(*need)).collect();
            joined.request = request.clone();
            Joined { point: joined, origin: point.n }
        })
        .collect()
}

fn touches(points: &[Point]) -> Vec<String> {
    points.iter().flat_map(|point| point.touches.iter().cloned()).collect()
}

fn has_standard(data: &Data, package: &Package) -> bool {
    package.requests.iter().any(|id| data.requests.get(id).is_some_and(|rec| rec.r.kind == "standard"))
}

async fn package_entry(manager: &Manager, package: &Package, text: &str) {
    let sessions = manager.store.read(|data| data.sessions_of(package));
    let data = json!({"package": package.id, "text": text, "hold_until_ms": package.hold_until_ms, "joined": package.requests, "urgent": package.urgent});
    manager.entry_all(&sessions, kinds::PACKAGE, data).await;
}

/// What the hold of a package is, in a sentence.
fn hold_line(manager: &Manager, package: &Package) -> String {
    if package.urgent {
        manager.t("pkg_urgent", &[("package", &package.id)])
    } else {
        let minutes = package.hold_until_ms.saturating_sub(now_ms()) / 60_000;
        let time = if minutes >= 120 { manager.t("time_hours", &[("count", &(minutes / 60).to_string())]) } else { manager.t("time_minutes", &[("count", &minutes.to_string())]) };
        manager.t("pkg_held", &[("package", &package.id), ("tier", package.tier.as_str()), ("time", &time)])
    }
}

/// Put a validated request into a package.
pub async fn place(manager: &Arc<Manager>, id: &str) {
    let Ok(rec) = manager.request(id) else { return };
    if rec.r.stage != stage::VALIDATED || !rec.r.ended_as.is_empty() {
        return;
    }
    let kept = manager.store.read(|data| data.kept(id));
    // An urgent request never joins and nothing joins it; a standard change is always alone.
    let alone = rec.r.urgent || rec.r.kind == "standard";
    if !alone {
        let candidates: Vec<(Package, Vec<Point>, Vec<ReqRec>)> = manager.store.read(|data| {
            let mut found: Vec<&Package> = data
                .packages
                .values()
                .filter(|package| package.repo == rec.r.repo && package.stage == stage::HELD && !package.urgent && !has_standard(data, package))
                .collect();
            found.sort_by_key(|package| package.held_since_ms);
            found
                .into_iter()
                .map(|package| {
                    let points: Vec<Point> = joined(data, package).into_iter().map(|joined| joined.point).collect();
                    let members = package.requests.iter().filter_map(|id| data.requests.get(id).cloned()).collect();
                    (package.clone(), points, members)
                })
                .collect()
        });
        // Code first: plans that touch the same files would collide on landing.
        let mine = touches(&kept);
        for (package, points, _) in &candidates {
            let theirs = touches(points);
            if mine.iter().any(|a| theirs.iter().any(|b| policy::overlap(a, b))) {
                join(manager, &package.id, id, &manager.t("joined_files", &[])).await;
                return;
            }
        }
        // Then the model, one question for each pair.
        for (package, _, members) in &candidates {
            for member in members {
                let params = MatchParams { a_title: member.r.title.clone(), a_text: member.r.text.clone(), b_title: rec.r.title.clone(), b_text: rec.r.text.clone() };
                let answer: MatchAnswer = match manager.peer(flow::MATCH, json!(params)).await {
                    Ok(answer) => answer,
                    Err(error) => {
                        manager.unavailable(&format!("request:{id}"), flow::MATCH, std::slice::from_ref(&rec.r.session_id), &error).await;
                        return;
                    }
                };
                // The request may have moved on while the model thought.
                if manager.request(id).map(|now| now.r.stage != stage::VALIDATED).unwrap_or(true) {
                    return;
                }
                match answer.relation.trim() {
                    "same" if !rec.reopened => {
                        merge(manager, &member.r.id, id, answer.because.trim()).await;
                        return;
                    }
                    "together" => {
                        join(manager, &package.id, id, &manager.t("joined_together", &[("because", answer.because.trim())])).await;
                        return;
                    }
                    "contradict" => {
                        // It gets its own package, and neither builds until the person chose.
                        let package_id = create(manager, id).await;
                        let detail = manager.t(
                            "detail_contradiction",
                            &[("first", &member.r.id), ("first_title", &member.r.title), ("second", id), ("second_title", &rec.r.title), ("because", answer.because.trim())],
                        );
                        inbox::raise(
                            manager,
                            NewAsk {
                                kind: "contradiction".into(),
                                repo: rec.r.repo.clone(),
                                request: member.r.id.clone(),
                                other_request: id.to_owned(),
                                package: package_id.unwrap_or_default(),
                                title: rec.r.title.clone(),
                                subject: manager.t("subject_contradiction", &[("first", &member.r.title), ("second", &rec.r.title)]),
                                detail,
                                actions: inbox::actions(&["first", "second"]),
                                ..NewAsk::default()
                            },
                        )
                        .await;
                        return;
                    }
                    _ => {}
                }
            }
        }
    }
    manager.settled(&format!("request:{id}"));
    create(manager, id).await;
}

/// A new package for one request. Answers its id.
async fn create(manager: &Arc<Manager>, id: &str) -> Option<String> {
    let rec = manager.request(id).ok()?;
    let repo = manager.repo(&rec.r.repo).ok()?;
    let now = now_ms();
    let package = Package {
        id: manager.store.next_package_id(),
        repo: rec.r.repo.clone(),
        requests: vec![id.to_owned()],
        tier: rec.r.tier,
        urgent: rec.r.urgent,
        stage: stage::HELD.into(),
        hold_until_ms: if rec.start_wish == "now" { now } else { policy::hold_until(&repo.repo.policy, rec.r.tier, rec.r.urgent, now) },
        stopped: rec.start_wish == "wait",
        held_since_ms: now,
        parts: rec.r.parts.clone(),
        created_ms: now,
        ..Package::default()
    };
    manager.store.put_package(package.clone());
    manager.store.update_request(id, |rec| rec.r.package = package.id.clone());
    manager.store.set_stage(id, stage::HELD);
    let line = hold_line(manager, &package);
    package_entry(manager, &package, &line).await;
    manager.line(&rec.r.session_id, &line).await;
    manager.changed("package", &package.id, &package.repo);
    manager.changed("request", id, &package.repo);
    manager.changed("inbox", "", &package.repo);
    manager.look_now();
    Some(package.id)
}

/// A request joins a held package: the strictest tier counts, and a stricter tier's wait is
/// counted from when the package was first held.
async fn join(manager: &Arc<Manager>, package_id: &str, id: &str, why: &str) {
    let Ok(rec) = manager.request(id) else { return };
    let now = now_ms();
    let policy = manager.store.read(|data| data.repos.get(&rec.r.repo).map(|repo| repo.repo.policy.clone()).unwrap_or_default());
    let Some(package) = manager.store.update_package(package_id, |package| {
        if !package.requests.iter().any(|member| member == id) {
            package.requests.push(id.to_owned());
        }
        let before = package.tier;
        package.tier = package.tier.max(rec.r.tier);
        for part in &rec.r.parts {
            if !package.parts.contains(part) {
                package.parts.push(part.clone());
            }
        }
        // Joining does not restart the wait: the package starts when it would have.
        if rec.start_wish == "now" {
            package.hold_until_ms = now;
        } else if package.tier != before && !package.urgent {
            package.hold_until_ms = package.hold_until_ms.max(policy::hold_until(&policy, package.tier, false, package.held_since_ms));
        }
        if rec.start_wish == "wait" {
            package.stopped = true;
        }
    }) else {
        // The package left meanwhile: the request gets its own.
        create(manager, id).await;
        return;
    };
    manager.store.update_request(id, |rec| rec.r.package = package.id.clone());
    manager.store.set_stage(id, stage::HELD);
    manager.settled(&format!("request:{id}"));
    let line = format!("{} {}", manager.t("pkg_joined", &[("request", id), ("package", &package.id), ("why", why)]), hold_line(manager, &package));
    package_entry(manager, &package, &line).await;
    manager.line(&rec.r.session_id, &line).await;
    manager.changed("package", &package.id, &package.repo);
    manager.changed("request", id, &package.repo);
    manager.changed("inbox", "", &package.repo);
}

/// Is the request the same as one already open in its repository and not yet being built? Then
/// the newer of the two becomes a report on the older one, so many reports of one problem are one
/// piece of work. Then: is it what was already done? One model question for a whole list, not one
/// per pair. True when `rec` itself was merged away (its run ends). Err when the chat flow did not
/// answer (the request waits and is tried again).
pub async fn merge_same(manager: &Arc<Manager>, rec: &ReqRec) -> Result<bool, ()> {
    // A person reopened it: they want it done, whatever it resembles.
    if rec.reopened {
        return Ok(false);
    }
    let early = [stage::ARRIVED, stage::CLARIFYING, stage::ASSESSED, stage::PLANNED, stage::VALIDATED, stage::HELD];
    let others: Vec<ReqRec> = manager.store.read(|data| {
        let mut found: Vec<ReqRec> = data
            .requests
            .values()
            .filter(|other| other.r.id != rec.r.id && other.r.repo == rec.r.repo && other.r.ended_as.is_empty() && early.contains(&other.r.stage.as_str()))
            .cloned()
            .collect();
        found.sort_by_key(|other| other.r.created_ms);
        found
    });
    let candidates: Vec<SameCandidate> = others.iter().map(|other| candidate(&other.r.id, &other.r.title, &other.r.text)).collect();
    if let Some((other, because)) = same_as(manager, rec, candidates).await? {
        // Either may have moved on while the model thought.
        let still = |id: &str| manager.request(id).map(|now| now.r.ended_as.is_empty() && early.contains(&now.r.stage.as_str())).unwrap_or(false);
        if still(&rec.r.id) && still(&other) {
            let created = |id: &str| manager.request(id).map(|now| now.r.created_ms).unwrap_or_default();
            let (older, newer) = if created(&other) <= rec.r.created_ms { (other.clone(), rec.r.id.clone()) } else { (rec.r.id.clone(), other.clone()) };
            // The newer one leaves the held package it may be in.
            take_out(manager, &newer);
            merge(manager, &older, &newer, &because).await;
            return Ok(newer == rec.r.id);
        }
    }
    // Then what was already done: the repository's ledger, and finished work still on the board.
    let mut done = crate::ledger::done(manager, &rec.r.repo).await;
    let finished: Vec<crate::ledger::Entry> = manager.store.read(|data| {
        data.requests
            .values()
            .filter(|other| other.r.id != rec.r.id && other.r.repo == rec.r.repo && matches!(other.r.stage.as_str(), stage::LANDED | stage::SOAKING | stage::RELEASED))
            .filter(|other| other.r.ended_as.is_empty() || other.r.ended_as == "released")
            .map(|other| crate::ledger::Entry {
                event: if other.r.stage == stage::RELEASED { "released".into() } else { "landed".into() },
                request: other.r.id.clone(),
                title: other.r.title.clone(),
                text: other.r.text.clone(),
                versions: if other.r.stage == stage::RELEASED { vec![other.r.ended_reason.clone()] } else { Vec::new() },
                ms: other.r.updated_ms,
                ..crate::ledger::Entry::default()
            })
            .collect()
    });
    for entry in finished {
        if !done.iter().any(|known| known.request == entry.request) {
            done.push(entry);
        }
    }
    let mut listed: Vec<SameCandidate> = Vec::new();
    for entry in &done {
        if !listed.iter().any(|known| known.id == entry.request) {
            listed.push(candidate(&entry.request, &entry.title, &entry.text));
        }
    }
    if let Some((request, _)) = same_as(manager, rec, listed).await?
        && let Some(entry) = done.iter().find(|entry| entry.request == request)
    {
        already_done(manager, rec, entry).await;
        return Ok(true);
    }
    Ok(false)
}

/// The characters of a request's text the model reads in a list (the office model's share is 32k
/// tokens), and how many requests one question lists.
const SAME_TEXT: usize = 600;
const SAME_NEW_TEXT: usize = 1500;
const SAME_LIST: usize = 10;

fn candidate(id: &str, title: &str, text: &str) -> SameCandidate {
    SameCandidate { id: id.to_owned(), title: title.to_owned(), text: text.chars().take(SAME_TEXT).collect() }
}

/// The one of `candidates` the request is the same as, with the model's sentence; one question per
/// [`SAME_LIST`] of them. The id the model names is one of the list (the chat flow checks it, and
/// so does this).
async fn same_as(manager: &Arc<Manager>, rec: &ReqRec, candidates: Vec<SameCandidate>) -> Result<Option<(String, String)>, ()> {
    for chunk in candidates.chunks(SAME_LIST) {
        let params = SameParams { title: rec.r.title.clone(), text: rec.r.text.chars().take(SAME_NEW_TEXT).collect(), candidates: chunk.to_vec() };
        let answer: SameAnswer = match manager.peer(flow::SAME, json!(params)).await {
            Ok(answer) => answer,
            Err(error) => {
                manager.unavailable(&format!("request:{}", rec.r.id), flow::SAME, std::slice::from_ref(&rec.r.session_id), &error).await;
                return Err(());
            }
        };
        let named = answer.same_as.trim();
        if chunk.iter().any(|candidate| candidate.id == named) {
            return Ok(Some((named.to_owned(), answer.because.trim().to_owned())));
        }
    }
    Ok(None)
}

/// A plan the manager's model wrote: the plan of one task in the request's words has a single
/// point with no files, no walks and no approach.
fn model_made(plan: &cc_protocol::contracts::manage::Plan) -> bool {
    !plan.approach.is_empty() || plan.points.len() != 1 || plan.points.iter().any(|point| !point.touches.is_empty() || !point.walks.is_empty())
}

/// Once at start: the open reports not yet built are settled as not urgent unless their app
/// crashed, and matched again with one question each, so the
/// duplicates that came in before reports were matched on arrival become one piece of work. Those
/// still being read are matched by their own run.
pub async fn sweep(manager: &Arc<Manager>) {
    // A request the manager's model planned, before it stopped planning, and not yet built: its
    // plan is dropped and it goes to the builder as one task in its own words, like the rest.
    let planned: Vec<String> = manager.store.read(|data| {
        data.requests
            .values()
            .filter(|rec| rec.r.ended_as.is_empty() && matches!(rec.r.stage.as_str(), stage::PLANNED | stage::VALIDATED | stage::HELD))
            .filter(|rec| data.plan(&rec.r.id).is_some_and(|plan| model_made(&plan.plan)))
            .map(|rec| rec.r.id.clone())
            .collect()
    });
    for id in planned {
        if manager.request(&id).is_ok_and(|rec| rec.r.stage == stage::HELD) && !take_out(manager, &id) {
            continue;
        }
        manager.store.set_stage(&id, stage::ASSESSED);
        pipeline::spawn(manager, &id);
    }
    // A report is urgent only when its app crashed: those made urgent before that rule, and not
    // by a person, are settled again; a held one is placed again, where it may join other work.
    let settle: Vec<String> = manager.store.read(|data| {
        data.requests
            .values()
            .filter(|rec| rec.r.ended_as.is_empty() && !rec.r.fingerprint.is_empty() && !rec.crashed && rec.urgent_model && rec.urgent_person.is_none())
            .filter(|rec| matches!(rec.r.stage.as_str(), stage::ASSESSED | stage::PLANNED | stage::VALIDATED | stage::HELD))
            .map(|rec| rec.r.id.clone())
            .collect()
    });
    for id in settle {
        let Some(updated) = manager.store.update_request(&id, |rec| {
            rec.urgent_model = false;
            rec.r.urgent_because.clear();
            pipeline::settle_urgent(rec);
        }) else {
            continue;
        };
        if updated.r.stage == stage::HELD && take_out(manager, &id) {
            manager.store.set_stage(&id, stage::VALIDATED);
            pipeline::spawn(manager, &id);
        }
        manager.changed("request", &id, &updated.r.repo);
    }
    let ids: Vec<String> = manager.store.read(|data| {
        let mut found: Vec<&ReqRec> = data
            .requests
            .values()
            .filter(|rec| rec.r.ended_as.is_empty() && !rec.r.fingerprint.is_empty() && matches!(rec.r.stage.as_str(), stage::ASSESSED | stage::PLANNED | stage::VALIDATED | stage::HELD))
            .collect();
        found.sort_by_key(|rec| std::cmp::Reverse(rec.r.created_ms));
        found.into_iter().map(|rec| rec.r.id.clone()).collect()
    });
    for id in ids {
        let Ok(rec) = manager.request(&id) else { continue };
        if !rec.r.ended_as.is_empty() {
            continue;
        }
        if merge_same(manager, &rec).await.is_err() {
            // The chat flow does not answer: the runs of the requests match them when it does.
            return;
        }
    }
}

/// The request asks for what is already done: it is closed as one more report of that work, with
/// a line saying where the fix is (on the main branch, or in which release).
async fn already_done(manager: &Arc<Manager>, rec: &ReqRec, entry: &crate::ledger::Entry) {
    manager.next_run(&rec.r.id);
    let versions = entry.versions.iter().filter(|version| !version.is_empty()).cloned().collect::<Vec<_>>().join(", ");
    let line = if entry.event == "released" {
        manager.t("line_already_released", &[("title", &entry.title), ("request", &entry.request), ("versions", &versions)])
    } else {
        manager.t("line_already_landed", &[("title", &entry.title), ("request", &entry.request)])
    };
    take_out(manager, &rec.r.id);
    manager.store.update_request(&rec.r.id, |current| {
        current.r.ended_as = cc_protocol::contracts::manage::ended::MERGED.into();
        current.r.ended_reason = line.clone();
        current.r.merged_into = entry.request.clone();
    });
    manager.settled(&format!("request:{}", rec.r.id));
    manager.entry(&rec.r.session_id, kinds::STAGE, json!({"stage": "merged", "text": line})).await;
    manager.line(&rec.r.session_id, &line).await;
    crate::ledger::note(manager, rec, "closed", &line, "model", &entry.request);
    manager.changed("request", &rec.r.id, &rec.r.repo);
}

/// The same thing was asked twice: the newer request ends as merged into the older one, as one
/// more report of it. The older one goes on as it is: the newer text is in its own thread, and a
/// line in the older thread says who reported it again.
async fn merge(manager: &Arc<Manager>, older: &str, newer: &str, because: &str) {
    let Ok(new_rec) = manager.request(newer) else { return };
    let Ok(old_rec) = manager.request(older) else { return };
    manager.next_run(newer);
    manager.store.update_request(newer, |rec| {
        rec.r.ended_as = cc_protocol::contracts::manage::ended::MERGED.into();
        rec.r.ended_reason = manager.t("merged_reason", &[("into", older), ("because", because)]);
        rec.r.merged_into = older.to_owned();
    });
    manager.settled(&format!("request:{newer}"));
    let line = manager.t("line_merged", &[("into", older), ("title", &old_rec.r.title)]);
    manager.entry(&new_rec.r.session_id, kinds::STAGE, json!({"stage": "merged", "text": line})).await;
    manager.line(&new_rec.r.session_id, &line).await;
    manager.note(&old_rec.r.session_id, &manager.t("note_merged_in", &[("from", newer), ("title", &new_rec.r.title)])).await;
    let why = manager.t("why_merged", &[("into", older), ("title", &old_rec.r.title), ("because", &pipeline::sentence(because))]);
    crate::ledger::note(manager, &new_rec, "merged", &why, "model", older);
    manager.changed("request", newer, &new_rec.r.repo);
    manager.changed("request", older, &old_rec.r.repo);
}

/// Take a request out of the held package it is in. The package goes on without it, or is retired
/// when it was the only one. False when the request is in no held package.
pub fn take_out(manager: &Manager, id: &str) -> bool {
    let found = manager.store.read(|data| {
        let package = data.requests.get(id).and_then(|rec| data.packages.get(&rec.r.package))?;
        (package.stage == stage::HELD).then(|| package.clone())
    });
    let Some(package) = found else { return false };
    manager.store.update_request(id, |rec| rec.r.package.clear());
    let left: Vec<String> = package.requests.iter().filter(|member| *member != id).cloned().collect();
    if left.is_empty() {
        inbox::close_where(manager, "policy", "superseded", |ask| ask.ask.package == package.id);
        manager.store.retire_package(&package.id, "emptied");
    } else {
        let (tier, parts, policy) = manager.store.read(|data| {
            let members: Vec<&ReqRec> = left.iter().filter_map(|member| data.requests.get(member)).collect();
            let tier = members.iter().map(|rec| rec.r.tier).max().unwrap_or_default();
            let mut parts: Vec<String> = members.iter().flat_map(|rec| rec.r.parts.iter().cloned()).collect();
            parts.sort();
            parts.dedup();
            (tier, parts, data.repos.get(&package.repo).map(|rec| rec.repo.policy.clone()).unwrap_or_default())
        });
        manager.store.update_package(&package.id, |package| {
            package.requests = left.clone();
            package.parts = parts.clone();
            // A package of a lower tier now waits no longer than that tier's time.
            if tier < package.tier && !package.urgent {
                package.hold_until_ms = package.hold_until_ms.min(policy::hold_until(&policy, tier, false, package.held_since_ms));
            }
            package.tier = tier;
        });
    }
    manager.changed("package", &package.id, &package.repo);
    true
}

/// A package that could not be finished goes back: each of its requests is planned again with
/// what went wrong as the plan's note. Nothing is declined and no person is asked.
pub async fn give_back(manager: &Arc<Manager>, id: &str, why: &str) {
    let Ok(package) = manager.package(id) else { return };
    inbox::close_where(manager, "policy", "superseded", |ask| ask.ask.package == package.id);
    for request in &package.requests {
        manager.store.update_request(request, |rec| rec.r.package.clear());
    }
    manager.store.retire_package(id, "given back");
    let line = manager.t("line_given_back", &[("why", why)]);
    for request in &package.requests {
        if let Ok(rec) = manager.request(request) {
            manager.note(&rec.r.session_id, &line).await;
        }
        pipeline::again(manager, request, why, false);
    }
    manager.changed("package", id, &package.repo);
    manager.look_now();
}

/// End a package that will not be built: its requests are declined. `by`: you | model.
pub async fn end(manager: &Arc<Manager>, id: &str, reason: &str, by: &str) {
    let Ok(package) = manager.package(id) else { return };
    inbox::close_where(manager, "policy", "superseded", |ask| ask.ask.package == package.id);
    manager.store.update_package(id, |package| package.stage = cc_protocol::contracts::manage::ended::DECLINED.into());
    for request in &package.requests {
        pipeline::decline(manager, request, reason, by).await;
    }
    manager.changed("package", id, &package.repo);
    manager.look_now();
}

/// `manage.package.edit`: the hold's buttons.
pub async fn edit(manager: &Arc<Manager>, params: &PackageEditParams) -> Result<(), RpcError> {
    let package = manager.package(&params.id)?;
    let running = matches!(package.stage.as_str(), stage::BUILDING | stage::PROVING);
    let held = package.stage == stage::HELD;
    if !running && !held {
        return Err(RpcError::new(codes::CONFLICT, manager.t("edit_too_late", &[("package", &package.id)])));
    }
    if params.start_now {
        if held {
            // Starting a major package now is the yes its hold waits for.
            inbox::close_where(manager, "person", "approve", |ask| ask.ask.kind == "approve_plan" && ask.ask.package == package.id);
            let updated = manager.store.update_package(&package.id, |package| {
                package.hold_until_ms = now_ms();
                package.stopped = false;
            });
            if let Some(updated) = updated {
                package_entry(manager, &updated, &manager.t("pkg_start_now", &[("package", &package.id)])).await;
            }
        } else {
            manager.store.update_package(&package.id, |package| package.stopped = false);
            job::tell(manager, &package.id, job::Msg::Resume);
        }
        manager.look_now();
    }
    if params.stop {
        // A held package no longer goes by the clock; a running job is told to stop with the
        // answer to its next beat.
        let updated = manager.store.update_package(&package.id, |package| package.stopped = true);
        if let Some(updated) = updated {
            package_entry(manager, &updated, &manager.t("pkg_stopped", &[("package", &package.id)])).await;
        }
    }
    if let Some(request) = &params.unbundle {
        if !held {
            return Err(RpcError::new(codes::CONFLICT, manager.t("unbundle_late", &[("package", &package.id)])));
        }
        if !package.requests.contains(request) || package.requests.len() < 2 {
            return Err(RpcError::invalid_params(format!("{request} is not bundled in {}", package.id)));
        }
        take_out(manager, request);
        manager.store.set_stage(request, stage::VALIDATED);
        // Its own package, not `place`: that would put it straight back.
        create(manager, request).await;
    }
    if let Some(request) = &params.join {
        let target = manager.store.read(|data| data.requests.get(request).and_then(|rec| data.packages.get(&rec.r.package)).cloned());
        let Some(target) = target else {
            return Err(RpcError::invalid_params(format!("{request} is not waiting in a package")));
        };
        if target.id == package.id {
            return Ok(());
        }
        if !held || target.stage != stage::HELD || target.repo != package.repo {
            return Err(RpcError::new(codes::CONFLICT, manager.t("join_not_waiting", &[])));
        }
        let why = manager.t("joined_by_you", &[]);
        for member in &package.requests {
            take_out(manager, member);
            join(manager, &target.id, member, &why).await;
        }
        manager.changed("package", &target.id, &target.repo);
    }
    manager.changed("package", &package.id, &package.repo);
    manager.changed("inbox", "", &package.repo);
    Ok(())
}

/// The holds as the policy has them now, once after the records are read: a waiting package
/// starts no later than its tier's time from when it was first held (a major one too, which
/// once waited for a yes), and the yes it waited for is no longer asked.
pub fn retime(manager: &Arc<Manager>) {
    inbox::close_where(manager, "policy", "superseded", |ask| ask.ask.kind == "approve_plan");
    let due: Vec<(String, u64)> = manager.store.read(|data| {
        data.packages
            .values()
            .filter(|package| package.stage == stage::HELD && !package.urgent)
            .filter_map(|package| {
                let policy = data.repos.get(&package.repo).map(|repo| repo.repo.policy.clone()).unwrap_or_default();
                let until = policy::hold_until(&policy, package.tier, false, package.held_since_ms);
                (package.hold_until_ms == 0 || package.hold_until_ms > until).then(|| (package.id.clone(), until))
            })
            .collect()
    });
    for (id, until) in due {
        if let Some(package) = manager.store.update_package(&id, |package| package.hold_until_ms = until) {
            manager.changed("package", &package.id, &package.repo);
        }
    }
    manager.changed("inbox", "", "");
}

/// The clock's look at the holds: per repository, when the Hold switch is off and nothing of the
/// repository is building, the package whose hold ended starts (an urgent one first, then the
/// one held longest).
pub fn tick(manager: &Arc<Manager>) {
    let now = now_ms();
    let (start, stranded): (Vec<String>, Vec<String>) = manager.store.read(|data| {
        // A dispatch that a restart cut off before the runner had the plan is tried again.
        let stranded: Vec<String> = data
            .packages
            .values()
            .filter(|package| package.stage == stage::BUILDING && package.session_id.is_empty() && !job::dispatching(manager, &package.id))
            .map(|package| package.id.clone())
            .collect();
        if data.hold {
            return (Vec::new(), stranded);
        }
        let mut start = Vec::new();
        for repo in data.repos.values().filter(|rec| rec.repo.managed) {
            let of_repo: Vec<&Package> = data.packages.values().filter(|package| package.repo == repo.repo.id).collect();
            if of_repo.iter().any(|package| matches!(package.stage.as_str(), stage::BUILDING | stage::PROVING)) {
                continue;
            }
            let mut due: Vec<&&Package> = of_repo
                .iter()
                .filter(|package| package.stage == stage::HELD && !package.stopped && package.hold_until_ms != 0 && package.hold_until_ms <= now)
                .filter(|package| data.asks_of(package).is_empty())
                .collect();
            due.sort_by_key(|package| (!package.urgent, package.held_since_ms));
            if let Some(first) = due.first() {
                start.push(first.id.clone());
            }
        }
        (start, stranded)
    });
    for id in stranded {
        if let Some(package) = manager.store.update_package(&id, |package| package.stage = stage::HELD.into()) {
            for request in &package.requests {
                manager.store.set_stage(request, stage::HELD);
            }
        }
    }
    for id in start {
        // Marked as building here, in the same step that chose it, so nothing else of the
        // repository starts beside it.
        manager.store.update_package(&id, |package| package.stage = stage::BUILDING.into());
        job::dispatch(manager, &id);
    }
}
