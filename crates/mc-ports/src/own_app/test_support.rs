use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

type Script = dyn FnMut(&str, &Value) -> Result<Value, ClientError> + Send;

/// A scripted owner with a log of every management call. The other runner
/// methods panic unless the test supplied a transcript to read.
pub struct Owner {
    script: Mutex<Box<Script>>,
    calls: Mutex<Vec<(String, Value)>>,
    entries: AtomicUsize,
    read: Option<ReadPage>,
    project: Option<String>,
}

impl Owner {
    pub fn new(
        script: impl FnMut(&str, &Value) -> Result<Value, ClientError> + Send + 'static,
    ) -> Self {
        Self {
            script: Mutex::new(Box::new(script)),
            calls: Mutex::default(),
            entries: AtomicUsize::new(0),
            read: None,
            project: None,
        }
    }

    /// Entorhinal knows every folder as this person's own project.
    pub fn with_personal_project(mut self, id: &str) -> Self {
        self.project = Some(id.to_owned());
        self
    }

    pub fn with_transcript(mut self, read: ReadPage) -> Self {
        self.read = Some(read);
        self
    }

    pub fn calls(&self) -> Vec<(String, Value)> {
        self.calls.lock().unwrap().clone()
    }

    /// Includes attempts that reached the transport but failed its last check.
    pub fn transport_entries(&self) -> usize {
        self.entries.load(Ordering::Relaxed)
    }
}

/// How Entorhinal answers `context.project` for a folder of a person's own
/// project: it names the project only to a read that asks for such folders,
/// and marks it then.
pub fn personal_project_reply(request: &Value, project: &str) -> Vec<u8> {
    let mut reply = json!({"result":{
        "project_id":null,"workspace_id":null,"domain":null,"via":"exact","members_digest":null,
        "stamp":{"incarnation":"0123456789abcdef","generation":1,"logPosition":0}}});
    if request["params"]["include_unmanaged"] == true {
        reply["result"]["project_id"] = json!(project);
        reply["result"]["unmanaged"] = json!(true);
    }
    serde_json::to_vec(&reply).unwrap()
}

impl RunnerClient for Owner {
    async fn entorhinal_call(
        &self,
        _: &SessionRef,
        body: Vec<u8>,
    ) -> Option<Result<Vec<u8>, EntorhinalRefusal>> {
        let request: Value = serde_json::from_slice(&body).unwrap();
        let project = self.project.as_ref()?;
        (request["method"] == "context.project")
            .then(|| Ok(personal_project_reply(&request, project)))
    }

    async fn own_app_call(
        &self,
        method: &str,
        params: Value,
        _: Duration,
        check: Option<DispatchCheck>,
    ) -> Result<Value, ClientError> {
        self.entries.fetch_add(1, Ordering::Relaxed);
        if check.as_ref().is_some_and(|check| !check()) {
            return Err(ClientError::refused(
                INPUT_NOT_ADMITTED,
                "input authority changed",
            ));
        }
        let reply = self.script.lock().unwrap()(method, &params);
        self.calls.lock().unwrap().push((method.to_owned(), params));
        reply
    }

    async fn read(&self, _: &SessionRef, _: ReadRequest) -> Result<ReadPage, ClientError> {
        Ok(self.read.clone().expect("unexpected session.read"))
    }

    async fn apply_view(
        &self,
        _: &SessionRef,
        _: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        panic!("unexpected session.apply_view")
    }

    async fn applied_view(&self, _: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
        panic!("unexpected session.applied_view")
    }

    async fn send(&self, _: &SessionRef, _: SendRequest) -> Result<SendReply, ClientError> {
        panic!("unexpected session.send")
    }

    async fn send_child(&self, _: &Child, _: SendRequest) -> Result<SendReply, ClientError> {
        panic!("the app task left through a managed runner")
    }

    async fn child_result(&self, _: &Child, _: RunResultRequest) -> Result<RunResult, ClientError> {
        panic!("the app task asked a managed runner for its answer")
    }

    async fn report_child_usage(&self, _: ReportRequest) {
        panic!("the app task reported usage to the managed runner")
    }
}

impl Router for Owner {
    async fn select(&self, _: SelectRequest) -> Result<SelectAnswer, RouteError> {
        panic!("the app task asked model routing")
    }

    async fn report(&self, _: ReportRequest) {
        panic!("the app task reported usage to model routing")
    }

    async fn cost_nothing_extra(&self) -> Option<bool> {
        panic!("the app task queried managed cost restrictions")
    }

    async fn spend_limit_status(&self) -> crate::spend::limit_status::Status {
        panic!("the app task asked the Spending Tracker")
    }
}
