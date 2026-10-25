//! Provider 插件契约与注册表。
//!
//! Provider 插件把宿主配置转换成一个或多个 Provider 服务，以及这些服务支持的模型定义。
//! 运行时无需知道插件封装的是 HTTP API、本地进程还是进程内模拟实现。

use std::collections::BTreeMap;
use std::sync::Arc;

use semver::Version;
use serde::{Deserialize, Serialize};

use crate::{BoxProviderService, JsonValue, Model, Models, StreamServiceExt};

/// Provider 期望宿主查找凭据的方式。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialDescriptor {
    /// Provider 不需要凭据。
    None,
    /// 宿主应解析 API key，优先使用指定的环境变量。
    ApiKey {
        /// 约定的环境变量名称。
        env: Option<String>,
    },
}

impl CredentialDescriptor {
    /// 已知时使用的约定环境变量。
    #[must_use]
    pub fn env(&self) -> Option<&str> {
        match self {
            Self::None => None,
            Self::ApiKey { env } => env.as_deref(),
        }
    }

    /// Provider 是否需要凭据。
    #[must_use]
    pub const fn required(&self) -> bool {
        matches!(self, Self::ApiKey { .. })
    }
}

/// 用户可选择的 Provider 插件的稳定描述。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderDescriptor {
    /// 供 `--provider`、模型和配置使用的稳定 Provider 标识。
    pub id: String,
    /// 面向用户的可读名称。
    pub name: String,
    /// 插件与 Provider 的语义版本。
    pub version: Version,
    /// 该 Provider 支持的 API 标识。
    pub apis: Vec<String>,
    /// 配置未指定 API 时使用的默认 API。
    pub default_api: Option<String>,
    /// 配置未指定模型时使用的默认模型。
    pub default_model: Option<String>,
    /// 凭据要求。
    pub credentials: CredentialDescriptor,
    /// 默认 Provider 的排序提示，数值越大优先级越高。
    pub priority: i32,
}

impl ProviderDescriptor {
    /// 构造不含 API 和模型的描述。
    #[must_use]
    pub fn new(id: impl Into<String>, name: impl Into<String>, version: Version) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            version,
            apis: Vec::new(),
            default_api: None,
            default_model: None,
            credentials: CredentialDescriptor::None,
            priority: 0,
        }
    }

    /// 添加支持的 API。
    #[must_use]
    pub fn api(mut self, api: impl Into<String>) -> Self {
        let api = api.into();
        if self.default_api.is_none() {
            self.default_api = Some(api.clone());
        }
        self.apis.push(api);
        self
    }

    /// 设置默认 API。
    #[must_use]
    pub fn default_api(mut self, api: impl Into<String>) -> Self {
        self.default_api = Some(api.into());
        self
    }

    /// 设置默认模型。
    #[must_use]
    pub fn default_model(mut self, model: impl Into<String>) -> Self {
        self.default_model = Some(model.into());
        self
    }

    /// 设置凭据要求。
    #[must_use]
    pub fn credentials(mut self, credentials: CredentialDescriptor) -> Self {
        self.credentials = credentials;
        self
    }

    /// 设置默认 Provider 的优先级。
    #[must_use]
    pub fn priority(mut self, priority: i32) -> Self {
        self.priority = priority;
        self
    }
}

/// 传给 Provider 插件的宿主配置。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProviderConfig {
    /// 选定的 Provider id。
    pub provider: String,
    /// 选定的 API；`None` 表示使用描述中的默认值。
    pub api: Option<String>,
    /// 选定的模型；`None` 表示使用构建结果或描述中的默认值。
    pub model: Option<String>,
    /// 可选的 API 基础 URL。
    pub base_url: Option<String>,
    /// 已解析的密钥；其优先级与存储由宿主负责。
    pub api_key: Option<String>,
    /// 附加请求头。
    pub headers: BTreeMap<String, String>,
    /// 建立请求的超时时间。
    pub timeout_ms: Option<u64>,
    /// Provider 最大重试次数。
    pub max_retries: Option<u32>,
    /// 允许的最大重试延迟。
    pub max_retry_delay_ms: Option<u64>,
    /// Provider 专用配置。
    pub metadata: JsonValue,
}

impl ProviderConfig {
    /// 构造 Provider 配置。
    #[must_use]
    pub fn new(provider: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            ..Self::default()
        }
    }
}

/// 构建 Provider 插件的结果。
pub struct ProviderBuild {
    /// 按 API id 索引的 Provider 服务。
    pub services: BTreeMap<String, BoxProviderService>,
    /// 本次 Provider 构建支持的模型。
    pub models: Vec<Model>,
    /// 本次构建的默认模型。
    pub default_model: Option<String>,
}

impl ProviderBuild {
    /// 构造 Provider 构建结果。
    #[must_use]
    pub fn new(services: BTreeMap<String, BoxProviderService>, models: Vec<Model>) -> Self {
        Self {
            services,
            models,
            default_model: None,
        }
    }

    /// 设置默认模型。
    #[must_use]
    pub fn with_default_model(mut self, model: impl Into<String>) -> Self {
        self.default_model = Some(model.into());
        self
    }
}

/// 注册或构建 Provider 插件时产生的错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderPluginError {
    /// 请求的 Provider id 未知。
    UnknownProvider(String),
    /// 插件拒绝了宿主配置。
    InvalidConfig {
        /// Provider id。
        provider: String,
        /// 校验失败信息。
        message: String,
    },
    /// 未提供必需凭据。
    MissingCredentials {
        /// Provider id。
        provider: String,
        /// 约定的环境变量。
        env: Option<String>,
    },
    /// Provider 构建服务失败。
    Build {
        /// Provider id。
        provider: String,
        /// 失败详情。
        message: String,
    },
    /// 请求的模型不受支持。
    UnknownModel {
        /// Provider id。
        provider: String,
        /// 请求的模型。
        model: String,
    },
    /// 选定的 API 没有对应的已构建服务。
    MissingApi {
        /// Provider id。
        provider: String,
        /// API id。
        api: String,
    },
}

impl std::fmt::Display for ProviderPluginError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownProvider(provider) => {
                write!(formatter, "unknown provider plugin `{provider}`")
            }
            Self::InvalidConfig { provider, message } => {
                write!(
                    formatter,
                    "invalid provider configuration for `{provider}`: {message}"
                )
            }
            Self::MissingCredentials {
                provider,
                env: Some(env),
            } => write!(
                formatter,
                "missing credentials for provider `{provider}`; set `{env}`"
            ),
            Self::MissingCredentials {
                provider,
                env: None,
            } => {
                write!(formatter, "missing credentials for provider `{provider}`")
            }
            Self::Build { provider, message } => {
                write!(formatter, "provider plugin `{provider}` failed: {message}")
            }
            Self::UnknownModel { provider, model } => {
                write!(
                    formatter,
                    "provider `{provider}` does not expose model `{model}`"
                )
            }
            Self::MissingApi { provider, api } => {
                write!(formatter, "provider `{provider}` did not build api `{api}`")
            }
        }
    }
}

impl std::error::Error for ProviderPluginError {}

/// Provider 扩展。
pub trait ProviderPlugin: Send + Sync + 'static {
    /// 暴露给宿主和配置界面的稳定元数据。
    fn descriptor(&self) -> ProviderDescriptor;

    /// 为一个会话构建 Provider 服务和模型定义。
    fn build(&self, config: &ProviderConfig) -> Result<ProviderBuild, ProviderPluginError>;
}

/// 可直接交给 tower-agent 会话的 Provider 构建结果。
pub struct ProviderSession {
    /// 本次构建的路由与模型目录。
    pub models: Models,
    /// 选定的模型。
    pub model: Model,
    stream_fn: crate::BoxStreamService,
}

impl ProviderSession {
    /// 克隆供 [`tower_agent_runtime::AgentOptions`] 使用的流服务。
    #[must_use]
    pub fn stream_fn(&self) -> crate::BoxStreamService {
        self.stream_fn.clone()
    }
}

/// Provider 插件注册表。
#[derive(Clone, Default)]
pub struct ProviderRegistry {
    plugins: BTreeMap<String, Arc<dyn ProviderPlugin>>,
}

impl std::fmt::Debug for ProviderRegistry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProviderRegistry")
            .field("providers", &self.provider_ids())
            .finish()
    }
}

impl ProviderRegistry {
    /// 构造空的 Provider 注册表。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册 Provider 插件。
    pub fn register(&mut self, plugin: Arc<dyn ProviderPlugin>) -> Result<(), ProviderPluginError> {
        let descriptor = plugin.descriptor();
        if descriptor.id.trim().is_empty() {
            return Err(ProviderPluginError::InvalidConfig {
                provider: String::new(),
                message: "provider id must not be empty".into(),
            });
        }
        self.plugins.insert(descriptor.id, plugin);
        Ok(())
    }

    /// 按字典序排列的 Provider id。
    #[must_use]
    pub fn provider_ids(&self) -> Vec<&str> {
        self.plugins.keys().map(String::as_str).collect()
    }

    /// 按默认 Provider 优先级排列的描述。
    #[must_use]
    pub fn descriptors(&self) -> Vec<ProviderDescriptor> {
        let mut descriptors: Vec<_> = self
            .plugins
            .values()
            .map(|plugin| plugin.descriptor())
            .collect();
        descriptors.sort_by(|left, right| {
            right
                .priority
                .cmp(&left.priority)
                .then_with(|| left.id.cmp(&right.id))
        });
        descriptors
    }

    /// 查找 Provider 描述。
    #[must_use]
    pub fn descriptor(&self, provider: &str) -> Option<ProviderDescriptor> {
        self.plugins.get(provider).map(|plugin| plugin.descriptor())
    }

    /// 构建一个 Provider 会话。
    pub fn build_session(
        &self,
        provider: &str,
        model: Option<&str>,
        mut config: ProviderConfig,
    ) -> Result<ProviderSession, ProviderPluginError> {
        let plugin = self
            .plugins
            .get(provider)
            .ok_or_else(|| ProviderPluginError::UnknownProvider(provider.to_owned()))?;
        let descriptor = plugin.descriptor();
        config.provider = descriptor.id.clone();
        config.model = model.map(str::to_owned).or(config.model);
        if config.api.is_none() {
            config.api.clone_from(&descriptor.default_api);
        }
        let api = config
            .api
            .clone()
            .or_else(|| descriptor.apis.first().cloned())
            .ok_or_else(|| ProviderPluginError::InvalidConfig {
                provider: descriptor.id.clone(),
                message: "provider declares no APIs".into(),
            })?;
        let build = plugin.build(&config)?;

        let mut models = Models::new();
        models.register_models(&descriptor.id, build.models.clone());
        for (service_api, service) in build.services {
            models.register_boxed(&descriptor.id, &service_api, service);
        }

        let model_id = config
            .model
            .clone()
            .or(build.default_model)
            .or(descriptor.default_model)
            .ok_or_else(|| ProviderPluginError::InvalidConfig {
                provider: descriptor.id.clone(),
                message: "provider declares no default model".into(),
            })?;
        let model = models
            .get_model(&descriptor.id, &model_id)
            .cloned()
            .ok_or_else(|| ProviderPluginError::UnknownModel {
                provider: descriptor.id.clone(),
                model: model_id,
            })?;
        if models.resolve(&descriptor.id, &api).is_none() {
            return Err(ProviderPluginError::MissingApi {
                provider: descriptor.id,
                api,
            });
        }

        let stream_fn = models.clone().boxed_stream();
        Ok(ProviderSession {
            models,
            model,
            stream_fn,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::task::{Context, Poll};

    use futures_util::{future::BoxFuture, stream};
    use tower::Service;

    use super::*;
    use crate::{AssistantEventStream, PiError, ProviderServiceExt, StreamRequest};

    #[derive(Clone)]
    struct TestStreamService;

    impl Service<StreamRequest> for TestStreamService {
        type Response = AssistantEventStream;
        type Error = PiError;
        type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, _request: StreamRequest) -> Self::Future {
            Box::pin(async { Ok(AssistantEventStream::new(stream::iter(Vec::new()))) })
        }
    }

    struct TestProvider;

    impl ProviderPlugin for TestProvider {
        fn descriptor(&self) -> ProviderDescriptor {
            ProviderDescriptor::new("test", "Test", Version::new(1, 0, 0))
                .api("test-api")
                .default_model("test-model")
                .credentials(CredentialDescriptor::ApiKey {
                    env: Some("TEST_API_KEY".into()),
                })
        }

        fn build(&self, config: &ProviderConfig) -> Result<ProviderBuild, ProviderPluginError> {
            if config.api_key.as_deref() != Some("secret") {
                return Err(ProviderPluginError::MissingCredentials {
                    provider: config.provider.clone(),
                    env: Some("TEST_API_KEY".into()),
                });
            }
            let model = Model {
                id: "test-model".into(),
                name: "test-model".into(),
                provider: "test".into(),
                api: "test-api".into(),
                ..Model::default()
            };
            let mut services = BTreeMap::new();
            services.insert("test-api".into(), TestStreamService.boxed_provider());
            Ok(ProviderBuild::new(services, vec![model]))
        }
    }

    #[test]
    fn registry_builds_a_session_and_routes_the_model() {
        let mut registry = ProviderRegistry::new();
        registry.register(Arc::new(TestProvider)).expect("register");
        let mut config = ProviderConfig::new("test");
        config.api_key = Some("secret".into());
        let session = registry
            .build_session("test", None, config)
            .expect("build session");
        assert_eq!(session.model.id, "test-model");
        assert!(session.models.supports(&session.model));
        let _ = session.stream_fn();
    }

    #[test]
    fn unknown_provider_and_model_are_reported() {
        let registry = ProviderRegistry::new();
        assert!(matches!(
            registry.build_session("missing", None, ProviderConfig::new("missing")),
            Err(ProviderPluginError::UnknownProvider(provider)) if provider == "missing"
        ));
    }
}
