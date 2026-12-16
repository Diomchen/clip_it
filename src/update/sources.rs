//! Transport only. Mirrors wrap a canonical GitHub URL, never supply a new trust root.
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use ureq::OrAnyStatus;
use url::Url;

use super::{USER_AGENT, UpdateInfo};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Source(pub(super) &'static str);

pub(super) const GITHUB: Source = Source("github.com");
const MIRRORS: &[Source] = &[
    Source("ghfast.top"),
    Source("gh-proxy.com"),
    Source("gh-proxy.org"),
];

pub(super) fn mirrors() -> &'static [Source] {
    if std::env::var_os("CLIP_IT_UPDATE_DIRECT_ONLY").as_deref() == Some("1".as_ref()) {
        &[]
    } else {
        MIRRORS
    }
}

impl Source {
    fn url(self, canonical: &str) -> String {
        if self == GITHUB {
            canonical.to_owned()
        } else {
            format!("https://{}/{canonical}", self.0)
        }
    }

    // Don't let an accelerator redirect requests to another origin (including
    // local services). GitHub itself redirects releases to its asset CDN.
    fn allows(self, url: &Url) -> bool {
        url.scheme() == "https"
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none()
            && (url.domain() == Some(self.0)
                || (self == GITHUB
                    && matches!(
                        url.domain(),
                        Some(
                            "release-assets.githubusercontent.com"
                                | "objects.githubusercontent.com"
                        )
                    )))
    }

    pub(super) fn get(
        self,
        agent: &ureq::Agent,
        canonical: &str,
        deadline: Option<Instant>,
    ) -> Result<ureq::Response> {
        let mut url = Url::parse(&self.url(canonical)).context("无效的更新地址")?;
        for _ in 0..5 {
            if !self.allows(&url) {
                bail!("更新源重定向地址不受信任");
            }
            let mut request = agent
                .get(url.as_str())
                .set("User-Agent", USER_AGENT)
                .set("Accept-Encoding", "identity");
            if let Some(deadline) = deadline {
                let remaining = deadline
                    .checked_duration_since(Instant::now())
                    .context("更新请求超时")?;
                request = request.timeout(remaining);
            }
            // Never put expiring asset URLs or proxy credentials into diagnostics.
            let response = request
                .call()
                .or_any_status()
                .map_err(|error| anyhow::anyhow!("{}", error.kind()))?;
            match response.status() {
                200 => return Ok(response),
                301 | 302 | 303 | 307 | 308 => {
                    let location = response.header("Location").context("缺少更新重定向地址")?;
                    url = url.join(location).context("更新重定向地址无效")?;
                }
                status => bail!("HTTP {status}"),
            }
        }
        bail!("更新源重定向次数过多")
    }
}

pub(super) fn agent() -> Result<ureq::Agent> {
    // With ureq default features disabled we must install the system TLS connector.
    let tls = native_tls::TlsConnector::new().context("初始化系统 TLS 组件失败")?;
    Ok(ureq::AgentBuilder::new()
        .tls_connector(Arc::new(tls))
        .https_only(true)
        .redirects(0)
        .try_proxy_from_env(true)
        .timeout_connect(Duration::from_secs(5))
        .timeout_read(Duration::from_secs(20))
        .timeout_write(Duration::from_secs(10))
        .build())
}

/// A healthy origin is authoritative. On failure, check the backups together:
/// a cached, correctly signed old release must not hide a newer signed one.
pub(super) fn check(
    backups: &[Source],
    check_one: impl Fn(Source) -> Result<Option<UpdateInfo>> + Sync,
) -> Result<Option<UpdateInfo>> {
    let error = match check_one(GITHUB) {
        Ok(result) => return Ok(result),
        Err(error) => error,
    };
    let mut failures = vec![format!("github.com: {error:#}")];
    let mut verified = Vec::new();
    std::thread::scope(|scope| {
        let workers: Vec<_> = backups
            .iter()
            .map(|&source| {
                let check_one = &check_one;
                (source, scope.spawn(move || check_one(source)))
            })
            .collect();
        for (source, worker) in workers {
            match worker.join() {
                Ok(Ok(result)) => verified.push(result),
                Ok(Err(err)) => failures.push(format!("{}: {err:#}", source.0)),
                Err(_) => failures.push(format!("{}: 检查线程异常", source.0)),
            }
        }
    });
    verified
        .into_iter()
        .max_by(|a, b| {
            a.as_ref()
                .map(|x| &x.version)
                .cmp(&b.as_ref().map(|x| &x.version))
        })
        .with_context(|| format!("所有更新源均不可用：{}", failures.join("；")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirects_are_restricted_to_the_active_origin() {
        let url = super::super::MANIFEST_URL;
        assert!(GITHUB.allows(&Url::parse(url).unwrap()));
        assert!(
            GITHUB
                .allows(&Url::parse("https://release-assets.githubusercontent.com/asset").unwrap())
        );
        for &mirror in MIRRORS {
            assert_eq!(mirror.url(url), format!("https://{}/{url}", mirror.0));
            let base = Url::parse(&mirror.url(url)).unwrap();
            let allowed = |location: &str| mirror.allows(&base.join(location).unwrap());
            assert!(allowed(
                "/https://github.com/Diomchen/clip_it/releases/download/v1/test"
            ));
            assert!(!allowed(url));
            assert!(!allowed(&format!("https://{}.example.org/", mirror.0)));
            assert!(!allowed(&format!("https://{}@127.0.0.1/", mirror.0)));
            assert!(!allowed(&format!("http://{}/", mirror.0)));
            assert!(!allowed("//127.0.0.1:42490/"));
        }
    }
}
