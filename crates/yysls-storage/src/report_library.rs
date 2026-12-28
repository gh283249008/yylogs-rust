//! The cloud endpoints expose a list of metadata and one report overview.
//! No raw sessions, per-fight views or ranking requests are needed by the home page.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{anyhow, bail, ensure, Result};
use serde::{de::DeserializeOwned, Deserialize, Deserializer};

use super::{valid_path_id, HttpError, UploadClient};

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ReportLibrary {
    reports: Vec<ReportSummary>,
}

impl ReportLibrary {
    pub fn len(&self) -> usize {
        self.reports.len()
    }

    pub fn is_empty(&self) -> bool {
        self.reports.is_empty()
    }

    /// The deployed list route has no server-side pagination. Page locally
    /// without re-fetching the account's metadata or cloning its rows.
    pub fn page(&self, page: usize, size: usize) -> &[ReportSummary] {
        let start = page.saturating_mul(size).min(self.len());
        &self.reports[start..start.saturating_add(size).min(self.len())]
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportSummary {
    pub code: String,
    #[serde(skip)]
    pub url: String,
    /// Unix milliseconds, as returned by the website.
    pub start_time: Option<i64>,
    pub end_time: Option<i64>,
    #[serde(default, deserialize_with = "encounter_names")]
    pub encounters: Vec<String>,
    pub fight_count: Option<usize>,
    pub players: Option<usize>,
    #[serde(default)]
    pub archived: bool,
    pub mode: Option<String>,
}

fn encounter_names<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    let names = Option::<Vec<Option<String>>>::deserialize(d)?.unwrap_or_default();
    Ok(names
        .into_iter()
        .map(|v| v.unwrap_or_else(|| "未命名首领".into()))
        .collect())
}

#[derive(Debug, Clone, Deserialize)]
pub struct ReportDetail {
    pub code: String,
    #[serde(skip)]
    pub url: String,
    pub fights: Vec<ReportFight>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(from = "FightMetadata")]
pub struct ReportFight {
    pub id: u64,
    pub name: String,
    pub duration_seconds: Option<f64>,
    pub players: Option<usize>,
    pub outcome: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FightMetadata {
    id: u64,
    name: Option<String>,
    start_time: Option<f64>,
    end_time: Option<f64>,
    server_duration_sec: Option<f64>,
    players: Option<usize>,
    outcome: Option<Outcome>,
}

#[derive(Deserialize)]
struct Outcome {
    result: Option<String>,
}

impl From<FightMetadata> for ReportFight {
    fn from(f: FightMetadata) -> Self {
        let duration_seconds = f.server_duration_sec.or_else(|| {
            let elapsed = f.end_time? - f.start_time?;
            (elapsed >= 0.0).then_some(elapsed / 1000.0)
        });
        Self {
            id: f.id,
            name: f.name.unwrap_or_else(|| "未命名首领".into()),
            duration_seconds,
            players: f.players,
            outcome: f.outcome.and_then(|o| o.result),
        }
    }
}

impl UploadClient {
    pub fn library_url(&self) -> String {
        format!("{}/library", self.config.origin.trim_end_matches('/'))
    }

    pub fn report_url(&self, code: &str) -> Result<String> {
        ensure!(valid_path_id(code), "报告编号无效");
        Ok(format!(
            "{}/reports/{code}",
            self.config.origin.trim_end_matches('/')
        ))
    }

    /// Explicit refresh only. The existing WinHTTP transport bounds the response
    /// and shares the uploader's active login without exposing cookies to the UI.
    pub fn report_library(&self, cancel: &Arc<AtomicBool>) -> Result<ReportLibrary> {
        let mut library: ReportLibrary = self.read_report("/api/reports", cancel)?;
        for row in &mut library.reports {
            row.url = self.report_url(&row.code)?;
        }
        library
            .reports
            .sort_unstable_by(|a, b| b.start_time.cmp(&a.start_time).then_with(|| a.code.cmp(&b.code)));
        Ok(library)
    }

    pub fn report_detail(
        &self,
        report: &ReportSummary,
        cancel: &Arc<AtomicBool>,
    ) -> Result<ReportDetail> {
        self.read_overview(&report.code, cancel)
    }

    /// An explicit selection also works for administrators without requesting a
    /// site-wide index. Only the code is used to construct an authenticated GET.
    pub fn report_detail_from_link(&self, input: &str, cancel: &Arc<AtomicBool>) -> Result<ReportDetail> {
        let input = input.trim();
        let origin = self.config.origin.trim_end_matches('/');
        let path = input
            .strip_prefix(origin)
            .unwrap_or(input)
            .split(['?', '#'])
            .next()
            .unwrap_or("");
        let code = if let Some(tail) = path.strip_prefix("/reports/") {
            tail.trim_end_matches('/')
        } else if let Some(tail) = path.strip_prefix("/r/") {
            // The web router also accepts legacy /r/:code/:fight/:view links.
            tail.split('/').next().unwrap_or("")
        } else {
            input
        };
        ensure!(valid_path_id(code), "请输入本站的报告链接或报告编号");
        self.read_overview(code, cancel)
    }

    fn read_overview(&self, code: &str, cancel: &Arc<AtomicBool>) -> Result<ReportDetail> {
        let url = self.report_url(code)?;
        let mut result: ReportDetail = self.read_report(&format!("/api/report/{code}"), cancel)?;
        ensure!(result.code == code, "网站返回的报告编号不匹配");
        result.url = url;
        Ok(result)
    }

    fn read_report<T: DeserializeOwned>(&self, route: &str, cancel: &Arc<AtomicBool>) -> Result<T> {
        ensure!(!cancel.load(Ordering::Acquire), "已取消读取报告");
        let user = self.current_user().ok_or_else(|| anyhow!("请先登录上传器账号"))?;
        let list = route == "/api/reports";
        // On both supported servers the admin list queries every account. The
        // single-report route checks access for the signed-in user.
        if list && user.role.as_deref() != Some("user") {
            bail!("当前账号没有仅显示本人报告的接口，可粘贴报告链接查看单份报告，或在网页中打开报告库");
        }
        let headers: &[(&str, &str)] = if list {
            &[]
        } else {
            &[("X-YYSLS-Report-State", "1")]
        };
        let response = self.send_json(route, "GET", None, Some(cancel), headers);
        ensure!(!cancel.load(Ordering::Acquire), "已取消读取报告");
        ensure!(
            self.current_user().is_some_and(|u| u.id == user.id),
            "登录账号已更改，请重新读取报告"
        );
        let response = response?;
        match response.status {
            // Deserialize only the fields the UI displays. Large actor arrays and
            // historical attribution details are skipped by serde.
            200 => serde_json::from_slice(&response.body)
                .map_err(|_| anyhow!("网站报告格式不受支持，请在网页中查看")),
            status => {
                let message = match status {
                    401 => "登录已失效，请在上传工作台退出账号后重新登录。".into(),
                    403 => "当前账号无权查看这份报告".into(),
                    404 | 405 if list => "此版本的网站不支持读取报告列表，请在网页中查看".into(),
                    404 => "报告不存在或当前账号无权查看".into(),
                    _ => {
                        let info = serde_json::from_slice::<serde_json::Value>(&response.body).ok();
                        let key = if status == 202 { "message" } else { "error" };
                        info.as_ref()
                            .and_then(|v| v.get(key)?.as_str())
                            .filter(|s| !s.is_empty())
                            .unwrap_or(if status == 202 {
                                "报告尚未就绪，请稍后再查看"
                            } else {
                                "报告服务暂时不可用"
                            })
                            .to_owned()
                    }
                };
                Err(HttpError(status, message).into())
            }
        }
    }
}
