use super::*;

struct SavedWrapup {
    _dir: tempfile::TempDir,
    route: Route,
    setup: SetupRequest,
    settings: Settings,
    session: Session,
    store: crate::store::Store,
    db_path: std::path::PathBuf,
    trace: Arc<Trace>,
}

impl SavedWrapup {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (template, _, mut settings) = wrapup::ready();
        settings.memory_enabled = false;
        settings.project_docs_enabled = false;
        let route = crate::personal::tests::route(
            dir.path(),
            "personal",
            true,
            subc_protocol::scope::ScopeKind::Head,
        );
        let mut setup = crate::personal::tests::head_setup();
        setup.newest = template.index.entries().last().map(cursor);
        let db_path = dir.path().join("context.db");
        let db = ContextDb::create_for_tests(&db_path).unwrap();
        let mut session = Session::new(&route, &setup, template.features, Some(Arc::new(db)));
        session.index = template.index;
        session.index_ready = true;
        session.conditions.last_prompt_tokens = Some(20_000);
        let trace = Arc::new(Trace::default());
        *trace.runner.entries.lock().unwrap() = session.index.entries().to_vec();
        wrapup::schedule(&mut session, &trace.runner, &settings, 2).await;
        assert!(session.pending_wrapup_summary(&settings).is_some());
        let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
        Self {
            _dir: dir,
            route,
            setup,
            settings,
            session,
            store,
            db_path,
            trace,
        }
    }

    async fn publish(&mut self, until: u64) {
        wrapup::publish(
            &mut self.session,
            &self.trace.runner,
            &self.settings,
            1,
            until,
        )
        .await;
        assert_eq!(self.session.last_summary_ordinal(), Some(until - 1));
        assert!(self.trace.runner.offered.lock().unwrap().is_empty());
    }

    async fn reopen(&self, saved: &crate::store::Durable) -> crate::module::Module<SummaryClient> {
        self.store.save(&self.route.session, saved).unwrap();
        let module = crate::module::Module::new(
            SummaryClient(self.trace.clone()),
            self.settings.clone(),
            Some(ContextDb::open(&self.db_path).unwrap()),
            Some(crate::store::Store::open(&self.store.path).unwrap()),
        );
        module
            .setup(self.route.clone(), self.setup.clone())
            .unwrap();
        module.idle(&self.route.session).await.unwrap();
        module
    }

    fn assert_cut(&self, through: &str) {
        let offered = self.trace.runner.offered.lock().unwrap();
        assert_eq!(offered.len(), 1);
        assert_eq!(move_floor::cut_of(&offered[0]), Some(through));
    }
}

#[tokio::test(start_paused = true)]
async fn wrapup_history_a_reopened_worker_offers_the_committed_final_summary() {
    let mut chat = SavedWrapup::new().await;
    let before_publication = chat.session.durable();
    chat.publish(23).await;
    assert!(chat.session.wrapup_target.is_none());
    let _module = chat.reopen(&before_publication).await;
    chat.assert_cut("m22");
    assert!(chat
        .store
        .load(&chat.route.session)
        .unwrap()
        .wrapup_target
        .is_none());
}

#[tokio::test(start_paused = true)]
async fn wrapup_history_the_real_worker_shows_saved_history_when_the_app_waits() {
    check_app_wait("sign_in").await;
    // This refusal has no retry deadline, so only the app wait can make
    // the saved history eligible for a flush.
    check_app_wait("cost_unknown").await;
}

async fn check_app_wait(code: &'static str) {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
    let store_reader = crate::store::Store::open(&store.path).unwrap();
    let (session, _, mut settings) = wrapup::ready();
    settings.memory_enabled = false;
    settings.project_docs_enabled = false;
    let route = crate::personal::tests::route(
        dir.path(),
        "personal",
        true,
        subc_protocol::scope::ScopeKind::Head,
    );
    let key = route.session.clone();
    let mut setup = crate::personal::tests::head_setup();
    setup.newest = session.index.entries().last().map(cursor);
    let mut entries = session.index.entries().to_vec();
    // The fifth message exceeds the source chat's per-run cap. It stays
    // out of the first model call; the wait prevents sending it in the next.
    entries[4].parts[0].body = PartBody::Text {
        text: "a line of chat history\n".repeat(16_000).into(),
    };

    let mut choices = 0;
    let mut reply = String::new();
    let offers = Arc::new(Mutex::new(std::sync::Weak::<Trace>::new()));
    let before_wait = offers.clone();
    let app = Owner::new(move |method, params| {
        Ok(match method {
            "personal.task_model" => {
                choices += 1;
                if choices == 1 {
                    json!({"result":{"choice":{
                        "provider":"anthropic","model":"claude-haiku-5-5","sign_in":"fixture/account:one",
                        "context":400_000,"output":32_000,"source":"configured"
                    }}})
                } else {
                    let trace = before_wait.lock().unwrap().upgrade().unwrap();
                    assert!(
                        trace.runner.offered.lock().unwrap().is_empty(),
                        "the first summary must wait for the boundary"
                    );
                    json!({"result":{"none":{"code":code,"message":"Check the app settings before trying again","retryable":false}}})
                }
            }
            "personal.task_run" => {
                let prompt = params["messages"][0]["text"].as_str().unwrap();
                reply = mc_mock_runner::child::turn_one_reply(&mc_mock_runner::child::summarize(
                    prompt,
                ));
                json!({"result":{"task_id":params["task_id"],"state":"running"}})
            }
            "personal.task_result" => json!({"result":{"task_id":params["task_id"],"state":"done",
                "text":reply,"cut":false,"usage":{"input":100,"output":30,"cache_read":40,"cache_write":20}}}),
            "personal.task_end" => json!({"result":{"ended":true}}),
            _ => panic!("unexpected call {method}"),
        })
    });
    let trace = Arc::new(Trace {
        app: Some(app),
        ..Trace::default()
    });
    *offers.lock().unwrap() = Arc::downgrade(&trace);
    *trace.runner.entries.lock().unwrap() = entries;
    let module = crate::module::Module::new(
        SummaryClient(trace.clone()),
        settings,
        Some(db),
        Some(store),
    );
    module.setup(route, setup).unwrap();
    module.idle(&key).await.unwrap();
    run_wrapup(&module, &key, true).await;
    module.idle(&key).await.unwrap();

    let calls = trace.app.as_ref().unwrap().calls();
    let saved = store_reader.load(&key).unwrap();
    let methods: Vec<_> = calls.iter().map(|(method, _)| method.as_str()).collect();
    assert_eq!(
        methods
            .iter()
            .filter(|&&method| method == "personal.task_model")
            .count(),
        2,
        "{methods:?}; saved status: {:?}",
        saved.summarizer_status
    );
    assert!(
        saved.wrapup_target.is_some(),
        "{code} does not end the saved target"
    );
    let status = saved.summarizer_status.unwrap();
    assert!(
        status.no_model.is_some(),
        "the worker reached the wait for {code}"
    );
    if code == "cost_unknown" {
        assert!(saved.wrapup_retry.unwrap().next().is_none());
    }
    let offered = trace.runner.offered.lock().unwrap();
    assert_eq!(
        offered.len(),
        1,
        "saved history reaches the runner while the app waits for {code}"
    );
    assert_eq!(move_floor::cut_of(&offered[0]), Some("m3"));
}
