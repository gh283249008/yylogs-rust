use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crossbeam_channel::{bounded, Receiver, TryRecvError};
use yysls_storage::{ReportDetail, ReportLibrary, UploadClient, UploadUser};

#[derive(Debug, Clone, PartialEq, Eq)]
enum Request {
    List,
    Open(String),
}

#[derive(Debug)]
enum Page {
    List(ReportLibrary),
    Detail(ReportDetail),
}

type Reply = Result<Page, String>;
type Wake = dyn Fn() + Send + Sync;

trait Source: Send + Sync {
    fn account(&self) -> Option<UploadUser>;
    fn read(&self, request: Request, stop: &Arc<AtomicBool>) -> Reply;
}

impl Source for UploadClient {
    fn account(&self) -> Option<UploadUser> {
        self.current_user()
    }

    fn read(&self, request: Request, stop: &Arc<AtomicBool>) -> Reply {
        match request {
            Request::List => self.report_library(stop).map(Page::List),
            Request::Open(input) => self.report_detail_from_link(&input, stop).map(Page::Detail),
        }
        .map_err(|e| e.to_string())
    }
}

struct Active {
    request: Request,
    stop: Arc<AtomicBool>,
    result: Receiver<Reply>,
}

/// UI-thread state. A cancelled WinHTTP request keeps its slot until it returns.
/// Only the most recent selection can start after that, even across account changes.
pub struct Reports {
    client: Arc<dyn Source>,
    wake: Arc<Wake>,
    user: Option<UploadUser>,
    library: Option<ReportLibrary>,
    detail: Option<ReportDetail>,
    notice: String,
    active: Option<Active>,
    next: Option<Request>,
    preview: bool,
}

impl Reports {
    pub fn new(client: Arc<UploadClient>, wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self::with_source(client, Arc::new(wake))
    }

    fn with_source(client: Arc<dyn Source>, wake: Arc<Wake>) -> Self {
        let mut reports = Self {
            client,
            wake,
            user: None,
            library: None,
            detail: None,
            notice: "请先在上传工作台登录。".into(),
            active: None,
            next: None,
            preview: false,
        };
        reports.sync_account();
        reports
    }

    pub fn user(&self) -> Option<&UploadUser> {
        self.user.as_ref()
    }
    pub fn library(&self) -> Option<&ReportLibrary> {
        self.library.as_ref()
    }
    pub fn detail(&self) -> Option<&ReportDetail> {
        self.detail.as_ref()
    }
    pub fn notice(&self) -> &str {
        &self.notice
    }

    pub fn busy(&self) -> bool {
        self.next.is_some()
            || self
                .active
                .as_ref()
                .is_some_and(|a| !a.stop.load(Ordering::Acquire))
    }

    pub fn sync_account(&mut self) -> bool {
        if self.preview {
            return false;
        }
        let account = self.client.account();
        match (&self.user, &account) {
            (None, None) => return false,
            (Some(old), Some(new)) if old.id == new.id && old.role == new.role => {
                if old.username == new.username && old.display_name == new.display_name {
                    return false;
                }
                self.user = account;
            }
            _ => {
                self.cancel();
                self.user = account;
                self.library = None;
                self.detail = None;
                self.describe();
            }
        }
        true
    }

    fn describe(&mut self) {
        self.notice = match (&self.user, &self.library, &self.detail) {
            (None, _, _) => "请先在上传工作台登录。".into(),
            (_, _, Some(detail)) => format!("这份报告共 {} 场战斗。", detail.fights.len()),
            (_, Some(list), _) if list.is_empty() => "当前账号还没有报告。".into(),
            (_, Some(list), _) => format!("共 {} 份报告。", list.len()),
            (Some(user), _, _) if user.role.as_deref() == Some("user") => {
                "点击刷新查看我的报告，或粘贴本站的报告链接。".into()
            }
            _ => "请输入报告编号或粘贴本站的报告链接。".into(),
        };
    }

    pub fn refresh(&mut self) {
        self.submit(Request::List);
    }

    pub fn open(&mut self, input: &str) {
        self.submit(Request::Open(input.trim().to_owned()));
    }

    pub fn back(&mut self) {
        self.sync_account();
        self.cancel();
        self.detail = None;
        self.describe();
    }

    pub fn cancel(&mut self) {
        if self.busy() {
            self.notice = "已取消读取报告。".into();
        }
        self.next = None;
        if let Some(a) = &self.active {
            a.stop.store(true, Ordering::Release);
        }
    }

    fn submit(&mut self, request: Request) {
        if self.preview {
            return;
        }
        self.sync_account();
        let Some(user) = &self.user else { return };
        if request == Request::List && user.role.as_deref() != Some("user") {
            self.back();
            return;
        }
        if matches!(&request, Request::Open(input) if input.is_empty()) {
            self.cancel();
            self.notice = "请输入报告编号或粘贴本站的报告链接。".into();
            return;
        }
        if let Some(active) = &self.active {
            if active.request == request && !active.stop.load(Ordering::Acquire) {
                return;
            }
            active.stop.store(true, Ordering::Release);
            self.next = Some(request);
            self.notice = "正在切换报告…".into();
        } else {
            self.start(request);
        }
    }

    fn start(&mut self, request: Request) {
        let Some(user) = &self.user else { return };
        let id = user.id.clone();
        let client = Arc::clone(&self.client);
        let wake = Arc::downgrade(&self.wake);
        let stop = Arc::new(AtomicBool::new(false));
        let token = Arc::clone(&stop);
        let work = request.clone();
        let (send, result) = bounded(1);
        self.detail = None;
        self.notice = match &request {
            Request::List => "正在读取报告列表…",
            Request::Open(_) => "正在读取报告详情…",
        }
        .into();
        let worker = std::thread::Builder::new()
            .name("home-reports".into())
            .spawn(move || {
                let reply =
                    if token.load(Ordering::Acquire) || client.account().is_none_or(|u| u.id != id) {
                        Err("登录账号已更改，请重新读取。".into())
                    } else {
                        client.read(work, &token)
                    };
                if send.send(reply).is_ok() {
                    if let Some(wake) = wake.upgrade() {
                        wake();
                    }
                }
            });
        match worker {
            Ok(_) => {
                self.active = Some(Active {
                    request,
                    stop,
                    result,
                })
            }
            Err(e) => self.notice = format!("未能启动报告读取任务。{e}"),
        }
    }

    /// Called by the window notification, never by a periodic refresh timer.
    pub fn poll(&mut self) -> bool {
        let changed = self.sync_account();
        let Some(active) = &self.active else {
            return changed;
        };
        let reply = match active.result.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return changed,
            Err(TryRecvError::Disconnected) => Err("报告读取中断，请重试。".into()),
        };
        let cancelled = active.stop.load(Ordering::Acquire);
        self.active = None;
        if let Some(next) = self.next.take() {
            self.start(next);
            return true;
        }
        if cancelled || self.preview {
            return changed;
        }
        match reply {
            Ok(Page::List(list)) => self.library = Some(list),
            Ok(Page::Detail(detail)) => self.detail = Some(detail),
            Err(error) => {
                self.notice = error;
                return true;
            }
        }
        self.describe();
        true
    }

    pub fn load_preview(
        &mut self,
        user: UploadUser,
        library: ReportLibrary,
        detail: Option<ReportDetail>,
    ) {
        self.cancel();
        self.preview = true;
        self.user = Some(user);
        self.library = Some(library);
        self.detail = detail;
        self.describe();
    }
}

impl Drop for Reports {
    fn drop(&mut self) {
        if let Some(active) = &self.active {
            active.stop.store(true, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::{unbounded, RecvTimeoutError, Sender};
    use serde_json::json;
    use std::{sync::Mutex, time::Duration};

    type Call = (Request, Arc<AtomicBool>, Sender<Reply>);
    struct Script {
        user: Mutex<Option<UploadUser>>,
        calls: Sender<Call>,
    }

    impl Source for Script {
        fn account(&self) -> Option<UploadUser> {
            self.user.lock().unwrap().clone()
        }
        fn read(&self, request: Request, stop: &Arc<AtomicBool>) -> Reply {
            let (done, result) = bounded(1);
            self.calls.send((request, Arc::clone(stop), done)).unwrap();
            receive(&result)
        }
    }

    fn receive<T>(rx: &Receiver<T>) -> T {
        rx.recv_timeout(Duration::from_secs(5))
            .expect("missing synthetic response")
    }

    fn user(id: u32) -> UploadUser {
        serde_json::from_value(json!({"id": id, "role": "user"})).unwrap()
    }

    fn detail(code: &str) -> ReportDetail {
        ReportDetail {
            code: code.into(),
            url: format!("https://offline.invalid/reports/{code}"),
            fights: vec![],
        }
    }

    fn fixture() -> (Reports, Arc<Script>, Receiver<Call>, Receiver<()>) {
        let (calls, work) = unbounded();
        let (wake, ready) = unbounded();
        let script = Arc::new(Script {
            user: Mutex::new(Some(user(1))),
            calls,
        });
        let reports = Reports::with_source(
            script.clone(),
            Arc::new(move || {
                let _ = wake.send(());
            }),
        );
        (reports, script, work, ready)
    }

    #[test]
    fn latest_click_waits_for_the_previous_worker_and_rename_preserves_the_list() {
        let (mut r, script, work, ready) = fixture();
        r.refresh();
        let (request, stop, done) = receive(&work);
        assert_eq!(request, Request::List);
        r.refresh();
        assert!(r.busy() && !stop.load(Ordering::Acquire));
        done.send(Ok(Page::List(ReportLibrary::default()))).unwrap();
        receive(&ready);
        assert!(r.poll() && !r.busy() && r.library().unwrap().is_empty());
        script.user.lock().unwrap().as_mut().unwrap().display_name = Some("新名字".into());
        assert!(r.sync_account() && r.library().is_some() && !r.sync_account());
        r.open("old");
        let (_, stop, done) = receive(&work);
        for i in 1..=50 {
            r.open(&i.to_string());
        }
        assert!(stop.load(Ordering::Acquire) && work.is_empty());
        done.send(Err("stale".into())).unwrap();
        receive(&ready);
        assert!(r.poll() && r.busy() && !r.notice().contains("stale"));
        let (request, _, done) = receive(&work);
        assert_eq!(request, Request::Open("50".into()));
        done.send(Ok(Page::Detail(detail("50")))).unwrap();
        receive(&ready);
        assert!(r.poll() && !r.busy());
        assert_eq!(r.detail().unwrap().code, "50");
        r.back();
        assert!(r.detail().is_none() && r.library().is_some() && work.is_empty());
    }

    #[test]
    fn account_switch_logout_and_close_discard_pending_results() {
        let (mut r, script, work, ready) = fixture();
        r.refresh();
        let (_, stop, done) = receive(&work);
        r.open("queued");
        *script.user.lock().unwrap() = Some(user(2));
        assert!(r.sync_account() && !r.busy() && stop.load(Ordering::Acquire));
        done.send(Ok(Page::List(ReportLibrary::default()))).unwrap();
        receive(&ready);
        assert!(!r.poll() && r.library().is_none() && work.is_empty());
        r.open("x");
        let (_, _, done) = receive(&work);
        done.send(Err("old account".into())).unwrap();
        receive(&ready);
        *script.user.lock().unwrap() = None;
        assert!(r.poll() && r.user().is_none() && !r.notice().contains("old account"));
        r.refresh();
        r.open("logged-out");
        let mut admin = user(3);
        admin.role = Some("admin".into());
        *script.user.lock().unwrap() = Some(admin);
        r.refresh();
        assert!(!r.busy() && work.is_empty());
        r.open("selected");
        let (_, stop, done) = receive(&work);
        drop(r);
        assert!(stop.load(Ordering::Acquire));
        done.send(Ok(Page::Detail(detail("selected")))).unwrap();
        assert_eq!(
            ready.recv_timeout(Duration::from_secs(5)),
            Err(RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    fn preview_does_not_read_or_accept_an_old_error() {
        let (mut r, _, work, ready) = fixture();
        r.open("old");
        let (_, stop, done) = receive(&work);
        r.load_preview(user(4), ReportLibrary::default(), Some(detail("preview")));
        r.open("other");
        r.refresh();
        assert!(stop.load(Ordering::Acquire) && !r.busy() && !r.sync_account());
        done.send(Err("stale".into())).unwrap();
        receive(&ready);
        assert!(!r.poll() && work.is_empty());
        assert_eq!(r.detail().unwrap().code, "preview");
        assert_eq!(r.user().unwrap().id_key(), "4");
    }
}
