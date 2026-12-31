use super::*;
use rune::{Env, Runtime};

fn pump(rt: &mut Runtime<Workspace>, done: impl Fn(&Workspace) -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        for update in crate::task::headless::drain() {
            rt.update(|s, tx| update(s, tx));
        }
        rt.frame(1. / 60.);
        if done(&rt.state) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "project page work did not finish"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

fn idle(s: &Workspace) -> bool {
    s.project_pages.task.is_none() && !s.project_pages.mutating
}

fn automation_workspace() -> (
    tempfile::TempDir,
    Arc<crate::backend::Backend>,
    String,
    Runtime<Workspace>,
) {
    let profile = tempfile::tempdir().unwrap();
    let backend = crate::backend::RUNTIME
        .block_on(crate::backend::Backend::connect(profile.path().into()))
        .unwrap();
    let project = uuid::Uuid::new_v4().to_string();
    crate::backend::RUNTIME.block_on(backend.request(Method::POST,"/api/projects/command",Some(json!({"type":"saveProject","definition":{"schema":"inferay.project/1","id":project,"name":"Page test","description":"","instructions":"","repositories":[]},"expectedHash":null})))).unwrap();
    let mut view = Workspace::empty();
    view.profile = profile.path().into();
    view.backend = Arc::new(tokio::sync::OnceCell::new_with(Some(backend.clone())));
    view.projects[0].id = Some(project.clone());
    let mut rt = Runtime::new(view, crate::workspace::view, (1200., 850.), Env::default());
    rt.update(|s, tx| s.open_project_page("Automations", tx));
    pump(&mut rt, idle);
    assert!(
        rt.state.project_pages.error.is_none(),
        "{:?}",
        rt.state.project_pages.error
    );
    (profile, backend, project, rt)
}

#[test]
fn switching_automations_flushes_the_previous_selection_and_preserves_effort() {
    let _serial = crate::task::testing::serial();
    let (_profile, _backend, _project, mut rt) = automation_workspace();
    let mut create = |name: &str| {
        rt.update(|s, _| {
            s.edit_automation(None, Some((name, "Read files", Some(86400))));
            s.save_automation();
        });
        pump(&mut rt, idle);
        rt.state.project_pages.selected.clone().unwrap()
    };
    let a = create("First");
    let b = create("Second");
    for (id, effort) in [(&a, "low"), (&b, "high")] {
        rt.update(|s, _| s.choose_automation_option("reasoning", effort));
        let (x, y) = rt.find(&format!("automation-{id}")).unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        pump(&mut rt, idle);
        assert_eq!(rt.state.project_pages.selected.as_ref(), Some(id));
    }
    assert_eq!(rt.state.project_pages.text("reasoning"), "low");
    let rows = list(&rt.state.project_pages.data["catalog"], "automations");
    for (id, effort) in [(a, "high"), (b, "low")] {
        let item = rows.iter().find(|a| a["file"]["id"] == id).unwrap();
        assert_eq!(
            item["file"]["definition"]["execution"]["reasoningLevel"],
            effort
        );
        assert_eq!(item["enabled"], false);
    }
    rt.update(|s, _| {
        let repo = uuid::Uuid::new_v4().to_string();
        s.choose_automation_option("target", &repo);
        let draft = s.automation_definition().unwrap();
        assert_eq!(
            draft["execution"]["workingDirectory"],
            json!({"base":"repository","id":repo})
        );
        serde_json::from_value::<inferay_core::project_files::AutomationDefinition>(draft).unwrap();
    });
}

#[test]
fn project_pages_save_review_and_preserve_conflicting_drafts() {
    let _serial = crate::task::testing::serial();
    let (_profile, backend, project, mut rt) = automation_workspace();
    rt.update(|s, _| {
        s.edit_automation(None, Some(("Review", "Inspect project changes.", None)));
        s.save_automation();
    });
    pump(&mut rt, idle);
    let saved = {
        let s = &rt.state;
        assert!(
            s.project_pages.error.is_none(),
            "{:?}",
            s.project_pages.error
        );
        let saved = list(&s.project_pages.data["catalog"], "automations")
            .first()
            .unwrap()
            .clone();
        assert_eq!(saved["enabled"], false);
        assert!(list(&s.project_pages.data["history"], "runs").is_empty());
        saved
    };
    let id = text(&saved["file"], "id");
    rt.update(|s, _| s.review_automation(id.clone(), false));
    pump(&mut rt, idle);
    assert!(
        rt.state.project_pages.error.is_none(),
        "{:?}",
        rt.state.project_pages.error
    );
    assert!(rt.state.project_pages.review.as_ref().unwrap()["inputsHash"].is_string());
    rt.frame(1. / 60.);
    assert!(rt.find("approve-automation").is_some());
    rt.update(|s, _| {
        s.project_pages.review = None;
        s.project_pages.screen = "detail";
    });
    rt.update(|s, _| s.edit_automation(Some(saved.clone()), None));
    let mut changed = saved["file"]["definition"].clone();
    changed["name"] = json!("External edit");
    crate::backend::RUNTIME.block_on(backend.request(Method::POST,"/api/projects/command",Some(json!({"type":"saveDefinition","projectId":project,"path":saved["file"]["sourcePath"],"content":changed.to_string(),"expectedHash":saved["file"]["sourceHash"]})))).unwrap();
    rt.update(|s, _| {
        s.project_pages.set("name", "My retained draft");
        s.save_automation();
    });
    pump(&mut rt, idle);
    assert!(rt.state.project_pages.error.is_some());
    assert_eq!(rt.state.project_pages.screen, "detail");
    assert_eq!(rt.state.project_pages.text("name"), "My retained draft");
    rt.update(|s, tx| {
        s.open_project_page("Memory", tx);
        assert_eq!(s.project_pages.page, Some("Automations"));
        assert_eq!(s.project_pages.text("name"), "My retained draft");
        s.project_pages.original = Value::Null;
        s.project_pages.error = None;
        s.project_pages.mutating = false;
        s.open_project_page("Memory", tx);
    });
    pump(&mut rt, |s| idle(s) && !s.project_pages.graph.is_null());
    assert!(
        rt.state.project_pages.error.is_none(),
        "{:?}",
        rt.state.project_pages.error
    );
    rt.frame(1. / 60.);
    assert!(rt.find("memory-graph").is_some());
}

#[test]
fn schedule_labels_and_summaries_follow_triggers() {
    use super::automations::{display_time, schedule_label, schedule_summary};
    assert_eq!(schedule_label(&json!({"kind":"manual"})), "Manual only");
    assert_eq!(
        schedule_label(&json!({"kind":"interval","seconds":3600})),
        "Every hour"
    );
    assert_eq!(
        schedule_label(&json!({"kind":"interval","seconds":1800})),
        "Every 30 minutes"
    );
    assert_eq!(display_time("00:15"), "12:15 AM");
    assert_eq!(display_time("13:30"), "1:30 PM");
    assert_eq!(
        schedule_summary(
            &json!({"kind":"calendar","days":[1,3],"times":["09:00"],"timezone":"UTC"})
        ),
        "Mon, Wed at 9:00 AM · UTC"
    );
    assert_eq!(
        schedule_summary(
            &json!({"kind":"calendar","days":[1,2,3,4,5,6,7],"times":["18:45"],"timezone":"UTC"})
        ),
        "Every day at 6:45 PM · UTC"
    );
}

#[test]
fn long_automation_instructions_scroll_above_provider_controls() {
    let _serial = crate::task::testing::serial();
    for width in [1728., 920.] {
        let mut state = Workspace::empty();
        state.projects[0].name = "Aivre".into();
        state.project_pages.page = Some("Automations");
        state.project_pages.project = "fixture".into();
        let title = "Aivre · Reduce one code area by 1%";
        let instructions = "Read the project notes and review all changed files.\n\n".repeat(40);
        state.edit_automation(None, Some((title, &instructions, None)));
        let mut definition = state.project_pages.draft.clone();
        definition["trigger"] = json!({"kind":"calendar","times":["07:00"],"days":[1,2,3,4,5,6,7],"timezone":"America/New_York"});
        definition["execution"]["model"] = json!("");
        let saved = json!({"file":{"id":definition["id"],"definition":definition},"enabled":true});
        state.project_pages.data = json!({"catalog":{"automations":[saved]}});
        state.project_pages.screen = "detail";
        state.edit_automation(Some(saved), None);
        let mut rt = Runtime::new(
            state,
            crate::workspace::view,
            (width, 980.),
            Env::new(false, 1.),
        );
        for _ in 0..8 {
            rt.frame(1. / 60.);
        }
        let bounds = |key: &str| {
            rt.presented(key)
                .unwrap_or_else(|| panic!("missing {key}"))
                .0
        };
        let frame = bounds("automation-instructions");
        let footer = bounds("automation-provider-bar");
        let text = bounds("project-instructions-input");
        rt.wheel_xy(frame[0] + ui(40.), frame[1] + ui(40.), 0., -160.);
        for _ in 0..30 {
            rt.frame(1. / 60.);
        }
        assert!(rt.presented("project-instructions-input").unwrap().0[1] < text[1]);
        assert_eq!(rt.presented("automation-provider-bar").unwrap().0, footer);
        assert!(text[3] > frame[3], "{text:?} {frame:?}");
        assert!(footer[1] + footer[3] <= frame[1] + frame[3] + 1.);
        assert_eq!(rt.state.project_pages.text("instructions"), instructions);
    }
}
