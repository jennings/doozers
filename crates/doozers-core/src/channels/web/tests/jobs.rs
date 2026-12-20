//! Router-level tests of the scheduled jobs page.

use crate::scheduler::RuntimeSpec;
use crate::sessions::Clock;

use super::agents::guest;
use super::*;

const NOW: &str = "2026-10-22T12:00:00Z";

struct FixedClock;

impl Clock for FixedClock {
    fn now(&self) -> Timestamp {
        NOW.parse().unwrap()
    }
}

/// Sends a request to `env`'s pages as `user`, with the clock at [`NOW`]; `form` is posted with
/// the CSRF token in front.
async fn send(
    env: &Env,
    user: WebUser,
    method: Method,
    path: &str,
    form: Option<&str>,
) -> Response {
    let app = WebApp::with_clock(
        env.channel.clone(),
        env.store.clone(),
        env.blobs.clone(),
        env.registry.live_config().clone(),
        env.route_list.clone(),
        env.jobs.clone(),
        Arc::new(FixedClock),
        env.shutdown.clone(),
    );
    let router = app
        .install(RouterBuilder::new())
        .build()
        .layer(Extension(user));
    let form = form.map(|form| format!("csrf={CSRF}&{form}"));
    call(router, method, path, &[], form.as_deref()).await
}

async fn jobs_page(env: &Env, user: WebUser) -> (StatusCode, String) {
    let response = send(env, user, Method::GET, "/jobs", None).await;
    (response.status(), body_text(response).await)
}

/// Posts `form` to `path` as `user`.
async fn post(env: &Env, user: WebUser, path: &str, form: &str) -> Response {
    send(env, user, Method::POST, path, Some(form)).await
}

/// The stored spec of job `id`; `None` once it's deleted.
async fn spec(env: &Env, id: doozers_store::RuntimeJobId) -> Option<serde_json::Value> {
    env.store.job(id).await.unwrap().map(|job| job.spec)
}

fn assert_to_list(response: &Response) {
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[LOCATION], "/jobs");
}

/// Stores a runtime job of `agent` created by `creator`: `cron` or a one-shot `at`.
pub(super) async fn create(
    env: &Env,
    agent: &str,
    creator: &str,
    schedule: &str,
    prompt: &str,
) -> doozers_store::RuntimeJobId {
    let (cron, at) = match schedule.parse::<Timestamp>() {
        Ok(at) => (None, Some(at)),
        Err(_) => (Some(schedule.to_owned()), None),
    };
    let spec = RuntimeSpec {
        cron,
        at,
        prompt: prompt.to_owned(),
        session: crate::config::JobSession::Isolated,
        conversation: None,
        disabled: false,
        changed_at: None,
    };
    env.store
        .job_create(
            AgentId::new(agent).unwrap(),
            UserId::new(creator).unwrap(),
            serde_json::to_value(spec).unwrap(),
            NOW.parse().unwrap(),
        )
        .await
        .unwrap()
        .id
}

/// Where `needle` is in `page`; panics if it isn't there.
fn position(page: &str, needle: &str) -> usize {
    page.find(needle)
        .unwrap_or_else(|| panic!("{needle:?} not in the page:\n{page}"))
}

#[tokio::test]
async fn the_owner_sees_every_agents_jobs_in_one_list_soonest_first() {
    let env = env().await;
    create(&env, "jeeves", "owner", "0 0 1 1 *", "Yearly review").await;
    create(&env, "bunter", "owner", "2026-10-22T12:00:01Z", "Stretch").await;
    create(&env, "bunter", "guest", "0 9 * * *", "Guest reminder").await;
    create(&env, "gone", "owner", "0 9 * * *", "Orphaned").await;
    env.store
        .job_set_last_run(
            AgentId::new("jeeves").unwrap(),
            doozers_store::JobKey::Config("morning".into()),
            "2026-10-22T08:00:00Z".parse().unwrap(),
        )
        .await
        .unwrap();

    let (status, page) = jobs_page(&env, owner()).await;
    let page = without_now(&page);

    assert_eq!(status, StatusCode::OK);
    // One table, with the agent of each job, soonest next run first: the one-shot in a second,
    // the config job within a day, the yearly job, then the job that doesn't run.
    let stretch = position(&page, "Stretch");
    let morning = position(&page, "<code>morning</code>");
    let yearly = position(&page, "Yearly review");
    let orphaned = position(&page, "Orphaned");
    assert!(stretch < morning && morning < yearly && yearly < orphaned);
    assert!(page[..stretch].contains(r#"<td data-label="Agent" class="m-meta">bunter</td>"#));
    assert!(
        page[stretch..morning]
            .contains(r#"<td data-label="Agent" class="m-meta">Jeeves (jeeves)</td>"#)
    );
    assert!(page.contains("From <code>morning.md</code>"));
    // The last run is within a day of the page's clock, so it reads relative with its tooltip; the
    // one-shot job is a second away, and the yearly job's next run is a date.
    assert!(page.contains(
        r#"<time datetime="2026-10-22T08:00:00Z" title="2026-10-22 08:00:00 UTC" data-absolute="22 Oct 26 8:00 am">4 hours ago</time>"#
    ));
    assert!(page.contains(r#"<time datetime="2026-10-22T12:00:01Z" title="2026-10-22 12:00:01 UTC" data-absolute="22 Oct 26 12:00 pm">in less than a minute</time>"#));
    assert!(page.contains(r#"data-absolute="1 Jan 27 12:00 am">1 Jan 27 12:00 am</time>"#));
    let orphaned_row = &page[page[..orphaned].rfind("<tr>").unwrap()..orphaned];
    assert!(orphaned_row.contains(r#"<span class="warn-text">"#));
    assert!(!page.contains("Guest reminder"));
}

#[tokio::test]
async fn the_tables_times_are_in_the_users_zone_and_formats_with_exact_tooltips() {
    use crate::time_format::{DateFormat, TimeFormat};
    use crate::users::User;

    let env = env().await;
    let mut owner_user = User::admin("owner", &["web:owner"]);
    owner_user.timezone = Some(jiff::tz::TimeZone::get("America/Los_Angeles").unwrap());
    owner_user.date_format = DateFormat::Iso;
    owner_user.time_format = TimeFormat::TwentyFourHour;
    env.channel.users().set(vec![owner_user]);
    // The page's clock is 2026-10-22 12:00 UTC (05:00 in Los Angeles, on daylight time, -07:00).
    // Three hours ahead, a day and more ahead in standard time after the clocks go back, and a
    // last run more than a day ago.
    create(&env, "bunter", "owner", "2026-10-22T15:00:00Z", "Soon").await;
    create(&env, "bunter", "owner", "2026-11-05T20:00:00Z", "Winter").await;
    env.store
        .job_set_last_run(
            AgentId::new("jeeves").unwrap(),
            doozers_store::JobKey::Config("morning".into()),
            "2026-10-20T04:05:09Z".parse().unwrap(),
        )
        .await
        .unwrap();

    let (status, page) = jobs_page(&env, owner()).await;
    let page = without_now(&page);

    assert_eq!(status, StatusCode::OK);
    for expected in [
        // Relative inside 24 hours, with the exact time in the zone and its offset.
        r#"<time datetime="2026-10-22T15:00:00Z" title="2026-10-22 08:00:00 -07:00" data-absolute="2026-10-22 08:00">in 3 hours</time>"#,
        // Standard time after the change on 1 November.
        r#"<time datetime="2026-11-05T20:00:00Z" title="2026-11-05 12:00:00 -08:00" data-absolute="2026-11-05 12:00">2026-11-05 12:00</time>"#,
        // Never seconds in the text, and the previous day in the user's zone.
        r#"<time datetime="2026-10-20T04:05:09Z" title="2026-10-19 21:05:09 -07:00" data-absolute="2026-10-19 21:05">2026-10-19 21:05</time>"#,
    ] {
        assert!(page.contains(expected), "{expected}\n{page}");
    }
}

#[tokio::test]
async fn other_users_see_only_the_jobs_they_scheduled() {
    let env = env().await;
    create(&env, "bunter", "guest", "0 9 * * *", "Guest reminder").await;
    create(&env, "jeeves", "owner", "0 9 * * *", "Owner reminder").await;

    let (status, page) = jobs_page(&env, guest()).await;

    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("Guest reminder"));
    assert!(!page.contains("Owner reminder"));
    // Config jobs deliver to the owner.
    assert!(!page.contains("morning"));
}

#[tokio::test]
async fn the_form_schedules_a_job_for_the_user_and_tells_the_scheduler() {
    let env = env().await;
    let seen = env.jobs.subscribe();
    let (_, page) = jobs_page(&env, owner()).await;
    assert!(page.contains(r#"href="/jobs/new""#));
    let form = body_text(send(&env, owner(), Method::GET, "/jobs/new", None).await).await;
    assert!(form.contains(r#"<option value="bunter">bunter</option>"#));
    // Examples are in the help text. A placeholder would look like a value already filled in.
    assert!(!form.contains("placeholder="), "{form}");
    // The script hides the schedule field the "Runs" choice doesn't use. Without it both show.
    for expected in [
        "/static/choice-fields-",
        r#"<div class="field" data-show-when="repeat=cron">"#,
        r#"<div class="field" data-show-when="repeat=once">"#,
    ] {
        assert!(form.contains(expected), "{expected}\n{form}");
    }

    let response = post(
        &env,
        owner(),
        "/jobs",
        "agent=bunter&repeat=cron&cron=0+9+*+*+1-5&at=&prompt=Stand-up%3F%0D%0ANotes.&session=dm",
    )
    .await;
    assert_to_list(&response);
    let once = post(
        &env,
        owner(),
        "/jobs",
        "agent=jeeves&repeat=once&cron=ignored&at=2026-10-22T18%3A30%3A00Z&prompt=Tea.&session=isolated",
    )
    .await;
    assert_to_list(&once);

    assert!(seen.has_changed().unwrap(), "the scheduler wasn't told");
    let jobs = env.store.jobs(None, None).await.unwrap();
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[0].agent, AgentId::new("bunter").unwrap());
    assert_eq!(jobs[0].creator, identity::owner());
    assert_eq!(
        jobs[0].spec,
        serde_json::json!({"cron": "0 9 * * 1-5", "prompt": "Stand-up?\nNotes.", "session": "dm"})
    );
    assert_eq!(
        jobs[1].spec,
        serde_json::json!({"at": "2026-10-22T18:30:00Z", "prompt": "Tea.", "session": "isolated"})
    );
}

/// The form's script stops submitting the schedule field "Runs" doesn't use, and the server
/// ignores it anyway; the field it does use is still required.
#[tokio::test]
async fn only_the_schedule_field_the_repeat_choice_names_counts() {
    let env = env().await;
    // A cron job posted with a time that isn't one, and a one-shot job posted with a bad cron
    // pattern: the unused field is neither validated nor stored.
    for form in [
        "agent=bunter&repeat=cron&cron=0+9+*+*+*&at=not+a+time&prompt=Tea.&session=isolated",
        "agent=jeeves&repeat=once&cron=0+9&at=2026-10-22T18%3A30%3A00Z&prompt=Tea.&session=isolated",
    ] {
        assert_to_list(&post(&env, owner(), "/jobs", form).await);
    }
    let jobs = env.store.jobs(None, None).await.unwrap();
    assert_eq!(
        jobs[0].spec,
        serde_json::json!({"cron": "0 9 * * *", "prompt": "Tea.", "session": "isolated"})
    );
    assert_eq!(
        jobs[1].spec,
        serde_json::json!({"at": "2026-10-22T18:30:00Z", "prompt": "Tea.", "session": "isolated"})
    );
    // The field the choice names can't be left out because the other one is filled in.
    for (form, error) in [
        (
            "agent=bunter&repeat=cron&at=2026-10-22T18%3A30%3A00Z&prompt=Tea.",
            "Write a cron schedule",
        ),
        (
            "agent=bunter&repeat=once&cron=0+9+*+*+*&prompt=Tea.",
            "Pick the time",
        ),
    ] {
        let response = post(&env, owner(), "/jobs", &format!("{form}&session=isolated")).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{form}");
        assert!(body_text(response).await.contains(error), "{form}");
    }
    assert_eq!(env.store.jobs(None, None).await.unwrap().len(), 2);
}

#[tokio::test]
async fn the_form_refuses_a_job_that_would_not_run_and_keeps_what_was_typed() {
    let env = env().await;
    for (form, status, error) in [
        (
            "agent=bunter&repeat=cron&cron=0+9+*+*+*&prompt=+",
            StatusCode::BAD_REQUEST,
            "Write a prompt",
        ),
        (
            "agent=bunter&repeat=cron&cron=0+9+*&prompt=Kept",
            StatusCode::BAD_REQUEST,
            "invalid cron pattern",
        ),
        (
            "agent=bunter&repeat=once&at=2026-10-22T11%3A00%3A00Z&prompt=Kept",
            StatusCode::BAD_REQUEST,
            "That time has passed",
        ),
        (
            "agent=nobody&repeat=cron&cron=0+9+*+*+*&prompt=Kept",
            StatusCode::BAD_REQUEST,
            "Pick an agent",
        ),
    ] {
        let response = post(&env, owner(), "/jobs", &format!("{form}&session=isolated")).await;
        assert_eq!(response.status(), status, "{form}");
        let page = body_text(response).await;
        assert!(page.contains(error), "{form}: {page}");
        if form.ends_with("Kept") {
            assert!(page.contains(">Kept</textarea>"), "{form}");
        }
    }
    // Without the token nothing is posted.
    let app = env.router(Some(owner()));
    let response = call(
        app,
        Method::POST,
        "/jobs",
        &[],
        Some("agent=bunter&repeat=cron&cron=0+9+*+*+*&prompt=p&session=dm"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    // A member may schedule with any agent, like an admin: the job is theirs.
    let response = post(
        &env,
        guest(),
        "/jobs",
        "agent=bunter&repeat=cron&cron=0+9+*+*+*&prompt=p&session=dm",
    )
    .await;
    assert_to_list(&response);
    let stored = env.store.jobs(None, None).await.unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].creator, guest().user);
    env.store.job_delete(stored[0].id).await.unwrap();
    assert!(env.store.jobs(None, None).await.unwrap().is_empty());

    // At most MAX_RUNTIME_JOBS_PER_USER with one agent.
    for _ in 0..crate::core_tools::MAX_RUNTIME_JOBS_PER_USER {
        create(&env, "bunter", "owner", "0 9 * * *", "p").await;
    }
    let full = post(
        &env,
        owner(),
        "/jobs",
        "agent=bunter&repeat=cron&cron=0+9+*+*+*&prompt=p&session=dm",
    )
    .await;
    assert_eq!(full.status(), StatusCode::CONFLICT);
    assert!(body_text(full).await.contains("Delete one first"));
}

#[tokio::test]
async fn edit_disable_enable_and_delete_change_only_the_users_own_jobs() {
    let env = env().await;
    let mine = create(
        &env,
        "bunter",
        "owner",
        "2026-10-23T09:00:00Z",
        "Call the dentist.",
    )
    .await;
    let theirs = create(&env, "bunter", "guest", "0 9 * * *", "Theirs.").await;
    let path = |id: doozers_store::RuntimeJobId, action: &str| format!("/jobs/{id}/{action}");

    // The edit form is filled in from the job, its time in the job's zone.
    let form = body_text(send(&env, owner(), Method::GET, &path(mine, "edit"), None).await).await;
    // The test configuration's time zone is UTC.
    assert!(form.contains(r#"value="2026-10-23T09:00""#), "{form}");
    assert!(form.contains(">Call the dentist.</textarea>"));
    assert!(form.contains(r#"data-show-when="repeat=once""#), "{form}");

    let mut seen = env.jobs.subscribe();
    let edited = post(
        &env,
        owner(),
        &path(mine, "edit"),
        "repeat=cron&cron=0+8+*+*+*&prompt=Every+morning.&session=dm",
    )
    .await;
    assert_to_list(&edited);
    assert!(seen.has_changed().unwrap());
    seen.borrow_and_update();
    assert_eq!(
        spec(&env, mine).await.unwrap(),
        serde_json::json!({"cron": "0 8 * * *", "prompt": "Every morning.", "session": "dm",
                           "changed_at": NOW})
    );

    assert_to_list(&post(&env, owner(), &path(mine, "disable"), "").await);
    assert_eq!(spec(&env, mine).await.unwrap()["disabled"], true);
    assert!(seen.has_changed().unwrap());
    let (_, page) = jobs_page(&env, owner()).await;
    assert!(page.contains(r#"<span class="warn-text">Disabled</span>"#));
    assert!(page.contains(&format!(r#"action="/jobs/{mine}/enable""#)));
    // An edit keeps it disabled.
    let edited = post(
        &env,
        owner(),
        &path(mine, "edit"),
        "repeat=cron&cron=0+7+*+*+*&prompt=Earlier.&session=dm",
    )
    .await;
    assert_to_list(&edited);
    assert_eq!(spec(&env, mine).await.unwrap()["disabled"], true);

    assert_to_list(&post(&env, owner(), &path(mine, "enable"), "").await);
    let enabled = spec(&env, mine).await.unwrap();
    assert_eq!(enabled.get("disabled"), None);
    assert_eq!(enabled["changed_at"], NOW);

    // Someone else's job is not there to change.
    for action in ["edit", "disable", "enable", "delete"] {
        let response = post(
            &env,
            owner(),
            &path(theirs, action),
            "repeat=cron&cron=0+1+*+*+*&prompt=Mine+now.&session=dm",
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{action}");
    }
    let response = send(&env, owner(), Method::GET, &path(theirs, "edit"), None).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(spec(&env, theirs).await.unwrap()["prompt"], "Theirs.");

    seen.borrow_and_update();
    assert_to_list(&post(&env, owner(), &path(mine, "delete"), "").await);
    assert_eq!(spec(&env, mine).await, None);
    assert!(seen.has_changed().unwrap());
}

#[tokio::test]
async fn an_edit_keeps_the_conversation_the_job_was_scheduled_in() {
    let env = env().await;
    let job = create(&env, "bunter", "owner", "0 9 * * *", "Stand-up?").await;
    let mut value = spec(&env, job).await.unwrap();
    value["conversation"] = serde_json::json!({"channel": "discord", "id": "1234"});
    env.store.job_update_spec(job, value).await.unwrap();

    let edited = post(
        &env,
        owner(),
        &format!("/jobs/{job}/edit"),
        "repeat=cron&cron=0+8+*+*+*&prompt=Earlier.&session=isolated",
    )
    .await;
    assert_to_list(&edited);
    let value = spec(&env, job).await.unwrap();
    assert_eq!(value["prompt"], "Earlier.");
    assert_eq!(
        value["conversation"],
        serde_json::json!({"channel": "discord", "id": "1234"})
    );
}

#[tokio::test]
async fn a_one_shot_job_whose_time_passed_while_disabled_must_be_edited_first() {
    let env = env().await;
    let job = create(&env, "bunter", "owner", "2026-10-22T11:00:00Z", "Too late.").await;
    let mut value = spec(&env, job).await.unwrap();
    value["disabled"] = true.into();
    env.store.job_update_spec(job, value).await.unwrap();

    let response = post(&env, owner(), &format!("/jobs/{job}/enable"), "").await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(
        body_text(response)
            .await
            .contains("Edit it to pick a new time")
    );
    assert_eq!(spec(&env, job).await.unwrap()["disabled"], true);
}

#[tokio::test]
async fn a_job_posted_while_the_agent_changes_hands_is_refused_if_it_isnt_the_users_after() {
    let env = env().await;
    let lock = env.registry.live_config().agent_lock().clone();
    let guard = lock.lock().await;
    let post = post(
        &env,
        owner(),
        "/jobs",
        "agent=bunter&repeat=cron&cron=0+9+*+*+*&at=&prompt=Hi&session=dm",
    );
    tokio::pin!(post);
    // The post waits for the change that is going on.
    tokio::select! {
        _ = &mut post => panic!("the job was created without waiting for the agent lock"),
        () = tokio::time::sleep(std::time::Duration::from_millis(100)) => {}
    }
    let mut bunter = env
        .registry
        .live_config()
        .get()
        .agents
        .get(&AgentId::new("bunter").unwrap())
        .unwrap()
        .clone();
    bunter.owner = Some(UserId::new("guest").unwrap());
    env.registry.live_config().replace_agent(bunter).unwrap();
    drop(guard);
    let response = post.await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let jobs = env.store.jobs(None, Some(owner().user)).await.unwrap();
    assert!(jobs.is_empty(), "{jobs:?}");
}

#[tokio::test]
async fn the_jobs_of_a_disabled_agent_have_no_next_run() {
    let env = env().await;
    create(&env, "bunter", "owner", "2026-10-22T12:00:01Z", "Stretch").await;
    create(&env, "jeeves", "owner", "0 0 1 1 *", "Yearly review").await;
    let (_, page) = jobs_page(&env, owner()).await;
    let page = without_now(&page);
    assert!(position(&page, "Stretch") < position(&page, "Yearly review"));

    let mut bunter = env
        .registry
        .live_config()
        .get()
        .agents
        .get(&AgentId::new("bunter").unwrap())
        .unwrap()
        .clone();
    bunter.disabled = true;
    env.registry.live_config().replace_agent(bunter).unwrap();
    // It doesn't run now, so it sorts after the job that does.
    let (_, page) = jobs_page(&env, owner()).await;
    let page = without_now(&page);
    assert!(position(&page, "Yearly review") < position(&page, "Stretch"));
}
