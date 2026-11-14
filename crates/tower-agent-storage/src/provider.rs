//! Provider 凭据域：命名空间 `provider`，key 为 provider 名。

use serde::{Deserialize, Serialize};

use super::{Namespace, Storage, StorageFuture, decode, encode};

const PROVIDER_NAMESPACE: &str = "provider";

fn provider_namespace() -> Namespace {
    Namespace::trusted(PROVIDER_NAMESPACE)
}

/// 一个登录过的 provider 的凭据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCredential {
    /// provider 标识（`anthropic` / `openai` / `deepseek` / `google` …）。
    pub provider: String,
    /// API key。
    pub api_key: String,
    /// 该 provider 下次默认使用的模型 id。
    pub model: Option<String>,
    /// 自定义端点（兼容端点 / 代理）。
    pub base_url: Option<String>,
    /// 最后更新时间（Unix 毫秒）。
    pub updated_at: i64,
}

/// 凭据存储：登录过的 provider。
///
/// 任何 [`Storage`] 自动实现它。
pub trait ProviderStore: Storage {
    /// 写入 / 覆盖一个 provider 凭据。
    fn put_provider(&self, credential: ProviderCredential) -> StorageFuture<'_, ()> {
        let namespace = provider_namespace();
        Box::pin(async move {
            let key = credential.provider.clone();
            let value = encode(&credential)?;
            self.put(&namespace, &key, value).await
        })
    }

    /// 取一个 provider 凭据。
    fn get_provider(&self, provider: &str) -> StorageFuture<'_, Option<ProviderCredential>> {
        let namespace = provider_namespace();
        let provider = provider.to_owned();
        Box::pin(async move {
            let Some(entry) = self.get(&namespace, &provider).await? else {
                return Ok(None);
            };
            decode(entry.value).map(Some)
        })
    }

    /// 列出全部 provider 凭据（按 provider 名排序）。
    fn list_providers(&self) -> StorageFuture<'_, Vec<ProviderCredential>> {
        let namespace = provider_namespace();
        Box::pin(async move {
            let mut credentials = self
                .list(&namespace, None)
                .await?
                .into_iter()
                .map(|entry| decode(entry.value))
                .collect::<Result<Vec<ProviderCredential>, _>>()?;
            credentials.sort_by(|left, right| left.provider.cmp(&right.provider));
            Ok(credentials)
        })
    }

    /// 删除一个 provider 凭据。
    fn remove_provider(&self, provider: &str) -> StorageFuture<'_, ()> {
        let namespace = provider_namespace();
        let provider = provider.to_owned();
        Box::pin(async move { self.delete(&namespace, &provider).await })
    }
}

impl<T> ProviderStore for T where T: Storage + ?Sized {}
