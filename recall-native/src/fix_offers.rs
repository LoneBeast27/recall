//! The app side of the in-app fixer (`recall-fixes`): the offers the recorder
//! found, the fixes already applied, and the user's clicks. A click starts
//! the recorder's helper (`recall-hdr.exe --fix-apply …`) on its own thread;
//! a change that needs an administrator goes through Windows' own prompt.
//! Nothing here changes the PC without a click, and never in a test build.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use recall_fixes::offer::{Dismissed, Offer, fixes_dir};
use recall_fixes::run::{self, Result as RunResult};
use recall_fixes::{FixId, Receipt, Store};

/// Offers and receipts are re-read at most this often (they are small files).
const REFRESH: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Snapshot {
    pub offers: Vec<Offer>,
    pub applied: Vec<Receipt>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Apply,
    Undo,
}

/// The last click's result, kept until the app restarts or the next click.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Last {
    pub fix: FixId,
    pub target: String,
    pub action: Action,
    pub result: RunResult,
}

static CACHE: Mutex<Option<(Instant, Snapshot)>> = Mutex::new(None);
static LAST: Mutex<Option<Last>> = Mutex::new(None);
static BUSY: AtomicBool = AtomicBool::new(false);

/// Never a fix from RecallTesting, `cargo test` or an offscreen build.
fn blocked() -> bool {
    crate::TESTING || cfg!(test) || crate::offscreen::enabled()
}

/// What Settings shows; empty in test builds (they never read the real folders).
pub fn snapshot() -> Snapshot {
    if blocked() {
        return preview();
    }
    let mut cache = CACHE.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((at, snap)) = cache.as_ref()
        && at.elapsed() < REFRESH
    {
        return snap.clone();
    }
    let snap = read();
    *cache = Some((Instant::now(), snap.clone()));
    snap
}

/// Layout pictures: an offscreen app with `RECALL_FIXES_PREVIEW` = a folder holding
/// `offers\` and `applied\` shows those (read only). Clicks stay blocked; the real
/// folders are never read from a test, RecallTesting or offscreen build.
fn preview() -> Snapshot {
    let Some(dir) = std::env::var_os("RECALL_FIXES_PREVIEW").filter(|_| crate::offscreen::enabled() && !cfg!(test)) else { return Snapshot::default() };
    let dir = std::path::PathBuf::from(dir);
    // Offers Recall no longer makes stay hidden here too, as in the real folders.
    let offers = Offer::list(&dir.join("offers")).into_iter().filter(|o| o.plan.fix.offered()).collect();
    Snapshot { offers, applied: Store::new(dir.join("applied")).list() }
}

fn read() -> Snapshot {
    let applied = Store::default_dir().map(|d| Store::new(d).list()).unwrap_or_default();
    // A "fixed" line the user closed stays closed after a restart (it used to come back at
    // every start, also long after the fix worked).
    let closed = fixes_dir().map(|d| Dismissed::closed(&d));
    let applied_shown = not_closed(&applied, closed.as_ref());
    // An offer for a fix that is already applied to the same program is stale.
    let offers = Offer::default_dir()
        .map(|d| Offer::list(&d))
        .unwrap_or_default()
        .into_iter()
        .filter(|o| !applied.iter().any(|r| r.fix == o.plan.fix && r.target.eq_ignore_ascii_case(&o.target)))
        .collect();
    Snapshot { offers: offered_only(offers), applied: applied_shown }
}

/// Offers for fixes Recall still offers: a file left from before a fix was turned off shows
/// no notice. Applied fixes stay listed, so Undo still works.
fn offered_only(offers: Vec<Offer>) -> Vec<Offer> {
    offers.into_iter().filter(|o| o.plan.fix.offered()).collect()
}

fn invalidate() {
    *CACHE.lock().unwrap_or_else(|p| p.into_inner()) = None;
}

/// The notice's close button after a result: the result line goes (the receipt stays).
pub fn clear_last() {
    *LAST.lock().unwrap_or_else(|p| p.into_inner()) = None;
}

pub fn running() -> bool {
    BUSY.load(Ordering::SeqCst)
}

pub fn last() -> Option<Last> {
    LAST.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

/// The notice's close button on "fixed" lines: remembered on disk, so they do not show again
/// at the next start. Undo for them is then gone from the notice; the receipt stays.
pub fn close_applied(receipts: &[Receipt]) {
    if blocked() {
        return;
    }
    if let Some(dir) = fixes_dir() {
        let closed = Dismissed::closed(&dir);
        for r in receipts.iter().filter(|r| r.fix != FixId::FpsPermission) {
            let _ = closed.add(r.fix, &r.target);
        }
    }
    invalidate();
}

/// The receipts whose "fixed" line was not closed for good. The FPS line is never closed for
/// good: it shows only while FPS is still refused, so hiding it on disk could hide a refusal
/// that is still there.
fn not_closed(applied: &[Receipt], closed: Option<&Dismissed>) -> Vec<Receipt> {
    applied.iter().filter(|r| r.fix == FixId::FpsPermission || !closed.is_some_and(|c| c.contains(r.fix, &r.target))).cloned().collect()
}

/// A fix applied (again): a line closed for an earlier apply of it must not hide the new one.
fn reopen_closed(fix: FixId, target: &str) {
    if let Some(dir) = fixes_dir() {
        let _ = Dismissed::closed(&dir).remove(fix, target);
    }
}

/// Not now: remembered on disk for this fix and program, so the recorder
/// does not offer it again after a restart.
pub fn dismiss(offer: &Offer) {
    if blocked() {
        return;
    }
    if let Some(dir) = fixes_dir() {
        let _ = Dismissed::new(&dir).add(offer.plan.fix, &offer.target);
        let _ = Offer::remove(&dir.join("offers"), offer.plan.fix, &offer.target);
    }
    invalidate();
}

/// The FPS permission offer, built here from the app's own state (not an offer file): stats
/// on, FPS refused for lack of the group, the installed Setup present, the account not already
/// waiting for its next sign-in, no receipt yet and no Not now. `needed` = the first three.
pub fn fps_offer(needed: bool) -> Option<Offer> {
    if let Some(preview) = preview_fps() {
        return Some(preview);
    }
    // After an Undo FPS stays refused until the next sign-in: no new offer this run.
    if blocked() || !needed || FPS_UNDONE.load(Ordering::SeqCst) || !crate::fps_setup::available() || crate::fps_setup::member() {
        return None;
    }
    let account = crate::fps_setup::account()?;
    let dir = fixes_dir()?;
    if Dismissed::new(&dir).contains(FixId::FpsPermission, &account) || Store::new(dir.join("applied")).find(FixId::FpsPermission, &account).is_some() {
        return None;
    }
    Some(Offer::new(recall_fixes::plan::fps_permission(&account), &account))
}

/// Layout pictures: an offscreen app with `RECALL_FIXES_PREVIEW_FPS` shows the FPS offer for a
/// made-up account (read only; clicks stay blocked).
fn preview_fps() -> Option<Offer> {
    (crate::offscreen::enabled() && !cfg!(test) && std::env::var_os("RECALL_FIXES_PREVIEW_FPS").is_some()).then(|| {
        let account = "S-1-5-21-1000000000-2000000000-3000000000-1001";
        Offer::new(recall_fixes::plan::fps_permission(account), account)
    })
}

/// The Fix click. `owner`: the app's window, which owns any administrator prompt.
pub fn apply(offer: Offer, owner: isize) {
    if offer.plan.fix == FixId::FpsPermission {
        return start_here(FixId::FpsPermission, offer.target.clone(), Action::Apply, move || {
            let outcome = crate::fps_setup::add_now(owner);
            match fps_receipt(&outcome, &offer, now()) {
                Some(receipt) => match Store::default_dir().map(|d| Store::new(d).save(&receipt)) {
                    Some(Ok(_)) => {
                        reopen_closed(FixId::FpsPermission, &receipt.target);
                        RunResult::DoneWithNote(FPS_ALLOWED.into())
                    }
                    _ => RunResult::DoneWithNote(format!("{FPS_ALLOWED} (Its undo record could not be saved, so Undo is not available here.)")),
                },
                None => fps_result(outcome),
            }
        });
    }
    start(offer.plan.fix, offer.target.clone(), Action::Apply, move |helper| {
        let result = run::apply(&offer.plan, &offer.target, helper, false);
        if result == RunResult::Done {
            reopen_closed(offer.plan.fix, &offer.target);
            if let Some(dir) = Offer::default_dir() {
                let _ = Offer::remove(&dir, offer.plan.fix, &offer.target);
            }
        }
        result
    });
}

/// The Undo click. `owner`: the app's window, which owns any administrator prompt.
pub fn undo(receipt: Receipt, owner: isize) {
    if receipt.fix == FixId::FpsPermission {
        return start_here(FixId::FpsPermission, receipt.target.clone(), Action::Undo, move || {
            if let Err(why) = fps_undo_allowed(&receipt, crate::fps_setup::account().as_deref()) {
                return RunResult::Failed(why);
            }
            match crate::fps_setup::remove_now(&receipt.target, owner) {
                crate::fps_setup::Outcome::Removed => {
                    let _ = Store::default_dir().map(|d| Store::new(d).remove(FixId::FpsPermission, &receipt.target));
                    FPS_UNDONE.store(true, Ordering::SeqCst);
                    RunResult::DoneWithNote("Removed. Sign out of Windows and back in to finish.".into())
                }
                crate::fps_setup::Outcome::Declined => RunResult::Declined,
                other => RunResult::Failed(other.text()),
            }
        });
    }
    start(receipt.fix, receipt.target.clone(), Action::Undo, move |helper| run::undo(&receipt, helper, false));
}

const FPS_ALLOWED: &str = "FPS is allowed. Sign out of Windows and back in to see it.";
/// Undone this run: FPS stays refused until the next sign-in, so no new offer until then.
static FPS_UNDONE: AtomicBool = AtomicBool::new(false);

/// The receipt for an FPS Fix: only when Recall's own add made the membership. "Already a
/// member" (someone else added it) and every other outcome leave no receipt, so Undo can never
/// remove a membership Recall did not add.
fn fps_receipt(outcome: &crate::fps_setup::Outcome, offer: &Offer, at: u64) -> Option<Receipt> {
    (*outcome == crate::fps_setup::Outcome::Added).then(|| Receipt {
        fix: FixId::FpsPermission,
        target: offer.target.clone(),
        applied_unix: at,
        plan: offer.plan.clone(),
        undo: vec![recall_fixes::Undo::LocalGroup { group_sid: "S-1-5-32-559".into(), account: offer.target.clone(), was_member: false }],
    })
}

/// What the notice says for an FPS Fix that left no receipt.
fn fps_result(outcome: crate::fps_setup::Outcome) -> RunResult {
    match outcome {
        crate::fps_setup::Outcome::AlreadyMember => RunResult::DoneWithNote("FPS is already allowed. Sign out of Windows and back in to see it.".into()),
        crate::fps_setup::Outcome::Declined => RunResult::Declined,
        other => RunResult::Failed(other.text()),
    }
}

/// Undo only Recall's own add, for this Windows account.
fn fps_undo_allowed(receipt: &Receipt, current: Option<&str>) -> Result<(), String> {
    let ours = receipt.undo.iter().any(|u| matches!(u, recall_fixes::Undo::LocalGroup { group_sid, account, was_member: false } if group_sid == "S-1-5-32-559" && *account == receipt.target));
    if !ours {
        return Err("this record does not show that Recall added the membership, so Undo leaves it alone".into());
    }
    if current != Some(receipt.target.as_str()) {
        return Err("this fix was applied by another Windows account; sign in as that account to undo it".into());
    }
    Ok(())
}

/// A fix the app applies itself (through Recall Setup), on its own thread.
fn start_here(fix: FixId, target: String, action: Action, work: impl FnOnce() -> RunResult + Send + 'static) {
    if blocked() || BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || {
        let result = work();
        crate::trace::player_log("fix", serde_json::json!({ "fix": fix.as_str(), "action": format!("{action:?}"), "outcome": outcome_word(&result) }));
        *LAST.lock().unwrap_or_else(|p| p.into_inner()) = Some(Last { fix, target, action, result });
        invalidate();
        BUSY.store(false, Ordering::SeqCst);
        // As `start`: the UI pass runs on wakes, so the notice shows the result now.
        mark_changed();
        crate::services::ui_wake::wake();
    });
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn start(fix: FixId, target: String, action: Action, work: impl FnOnce(&std::path::Path) -> RunResult + Send + 'static) {
    if blocked() || BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || {
        let result = match crate::services::daemon::controller_path() {
            Ok(helper) => work(&helper),
            Err(e) => RunResult::Failed(e),
        };
        crate::trace::player_log("fix", serde_json::json!({ "fix": fix.as_str(), "action": format!("{action:?}"), "outcome": outcome_word(&result) }));
        *LAST.lock().unwrap_or_else(|p| p.into_inner()) = Some(Last { fix, target, action, result });
        invalidate();
        BUSY.store(false, Ordering::SeqCst);
        // The UI pass runs on wakes: without one the notice would keep "Working…" until some
        // other wake. The pass draws when it takes this mark (`root_poll`).
        mark_changed();
        crate::services::ui_wake::wake();
    });
}

/// A fix finished since the UI pass last looked (set by the fix's thread).
static CHANGED: AtomicBool = AtomicBool::new(false);

fn mark_changed() {
    CHANGED.store(true, Ordering::Release);
}

/// The UI pass: a fix finished, so the notice draws its result now.
pub fn take_changed() -> bool {
    CHANGED.swap(false, Ordering::AcqRel)
}

/// The anonymous trace carries the outcome's kind only, never paths or error text.
fn outcome_word(r: &RunResult) -> &'static str {
    match r {
        RunResult::Done | RunResult::DoneWithNote(_) => "done",
        RunResult::Declined => "declined",
        RunResult::Failed(_) => "failed",
    }
}

/// The report text a failed fix pre-fills (the user sees and edits it before sending).
pub fn report_text(last: &Last, plan: Option<&recall_fixes::Plan>) -> String {
    let what = match last.action {
        Action::Apply => "apply",
        Action::Undo => "undo",
    };
    let mut text = format!("The fix \"{}\" ({}) failed to {what}.\n", last.fix.title(), last.fix.as_str());
    if let RunResult::Failed(e) = &last.result {
        text.push_str(&format!("Error: {e}\n"));
    }
    if let Some(plan) = plan {
        for step in &plan.steps {
            text.push_str(&format!("Step: {}\n", step.change.summary()));
        }
    }
    text
}

#[cfg(test)]
mod tests {

    /// Closing keeps a fixed line hidden after a restart, except the FPS line, which shows
    /// only while FPS is still refused (closing it for good could hide a real refusal).
    #[test]
    fn a_closed_line_stays_hidden_but_the_fps_line_is_never_closed_for_good() {
        let dir = std::env::temp_dir().join(format!("recall-fix-closed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let closed = Dismissed::closed(&dir);
        let receipt = |fix: FixId, target: &str| Receipt { fix, target: target.into(), applied_unix: 1, plan: recall_fixes::plan::fps_permission(target), undo: Vec::new() };
        let (mc, fps) = (receipt(FixId::MinecraftOverlayNvidia, r"C:\g\javaw.exe"), receipt(FixId::FpsPermission, "S-1-5-21-1-2-3-1001"));
        closed.add(mc.fix, &mc.target).unwrap();
        closed.add(fps.fix, &fps.target).unwrap();
        let shown: Vec<FixId> = not_closed(&[mc.clone(), fps.clone()], Some(&closed)).iter().map(|r| r.fix).collect();
        assert_eq!(shown, [FixId::FpsPermission], "the closed line stays hidden; FPS is left to its own rule");
        assert_eq!(not_closed(std::slice::from_ref(&mc), None).len(), 1, "no fixes folder: nothing hidden");
        let _ = std::fs::remove_dir_all(&dir);
    }
    use super::*;

    const ME: &str = "S-1-5-21-1-2-3-1001";

    fn fps_offer_for(account: &str) -> Offer {
        Offer::new(recall_fixes::plan::fps_permission(account), account)
    }

    #[test]
    fn only_recalls_own_add_leaves_a_receipt() {
        use crate::fps_setup::Outcome;
        let offer = fps_offer_for(ME);
        let r = fps_receipt(&Outcome::Added, &offer, 1).expect("added: a receipt");
        assert!(matches!(&r.undo[..], [recall_fixes::Undo::LocalGroup { was_member: false, .. }]));
        for other in [Outcome::AlreadyMember, Outcome::Declined, Outcome::Failed("x".into()), Outcome::Removed] {
            assert!(fps_receipt(&other, &offer, 1).is_none(), "{other:?}: no receipt");
        }
        assert!(matches!(fps_result(Outcome::AlreadyMember), RunResult::DoneWithNote(n) if n.contains("already allowed")));
        assert_eq!(fps_result(Outcome::Declined), RunResult::Declined);
    }

    #[test]
    fn undo_is_only_for_this_accounts_own_add() {
        use crate::fps_setup::Outcome;
        let receipt = fps_receipt(&Outcome::Added, &fps_offer_for(ME), 1).unwrap();
        assert_eq!(fps_undo_allowed(&receipt, Some(ME)), Ok(()));
        assert!(fps_undo_allowed(&receipt, Some("S-1-5-21-1-2-3-1002")).unwrap_err().contains("another Windows account"));
        assert!(fps_undo_allowed(&receipt, None).is_err());
        let mut theirs = receipt.clone();
        theirs.undo = vec![recall_fixes::Undo::LocalGroup { group_sid: "S-1-5-32-559".into(), account: ME.into(), was_member: true }];
        assert!(fps_undo_allowed(&theirs, Some(ME)).unwrap_err().contains("does not show"));
        // A record written without the field reads as "was a member": refused.
        let old: recall_fixes::Undo = serde_json::from_str(r#"{"LocalGroup":{"group_sid":"S-1-5-32-559","account":"S-1-5-21-1-2-3-1001"}}"#).unwrap();
        assert!(matches!(old, recall_fixes::Undo::LocalGroup { was_member: true, .. }));
    }

    #[test]
    fn an_offer_left_for_a_fix_that_is_off_shows_nothing() {
        let java = "C:/Games/x/jre25/bin/javaw.exe";
        let json = format!(r#"{{"plan":{{"fix":"MinecraftOverlayNvidia","steps":[{{"change":{{"DriverAppSetting":{{"vendor":"Nvidia","exe":"{java}","entry":"x/jre25/bin/javaw.exe","setting_id":550932728,"setting_name":"Vulkan/OpenGL present method","new_profile":"Recall: Minecraft 1a2b3c4d","to":[1,"Prefer layered on DXGI Swapchain"]}}}}}}]}},"target":"{java}","seen_unix":1794500000}}"#);
        let offer: Offer = serde_json::from_str(&json).expect("an offer file");
        assert!(offered_only(vec![offer]).is_empty(), "no notice for a fix that is off");
    }

    #[test]
    fn a_test_build_reads_nothing_and_applies_nothing() {
        assert_eq!(snapshot(), Snapshot::default());
        assert!(!running());
    }

    #[test]
    fn the_report_names_the_fix_the_error_and_each_step() {
        let last = Last { fix: FixId::MinecraftOverlayNvidia, target: r"C:\j\javaw.exe".into(), action: Action::Apply, result: RunResult::Failed("NvAPI_DRS_SaveSettings failed (-3)".into()) };
        let text = report_text(&last, None);
        assert!(text.contains("\"Show the overlay in Minecraft\" (minecraft-overlay-nvidia) failed to apply") && text.contains("SaveSettings failed (-3)"), "{text}");
    }

    #[test]
    fn a_finished_fix_is_taken_once_by_the_ui_pass() {
        mark_changed();
        assert!(take_changed(), "the pass sees the finished fix");
        assert!(!take_changed(), "and only once");
    }

    #[test]
    fn the_trace_holds_only_the_outcome_kind() {
        assert_eq!(outcome_word(&RunResult::Failed(r"C:\Users\name\x".into())), "failed");
    }
}
