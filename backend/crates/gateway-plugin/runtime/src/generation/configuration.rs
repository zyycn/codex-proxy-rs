//! 校验插件实例配置、敏感字段与能力绑定，生成安全的配置错误

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};

use gateway_admin::model::{
    AdminError,
    plugins::{instances::PluginInstance, state::PluginStateConfiguration},
};
use gateway_plugin_sdk::Manifest;
use secrecy::ExposeSecret as _;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::bindings::BindingPlan;

pub(super) const MAXIMUM_PARALLEL_PREPARATIONS: usize = 2;

/// 校验并发与包体暂存分别限额，避免等待候选准备时占用校验名额
pub(super) struct ValidationResources {
    validators: Arc<Semaphore>,
    staged_packages: Arc<Semaphore>,
    pub(super) schemas: Arc<ConfigurationSchemas>,
}

impl Default for ValidationResources {
    fn default() -> Self {
        Self {
            validators: Arc::new(Semaphore::new(MAXIMUM_PARALLEL_PREPARATIONS)),
            staged_packages: Arc::new(Semaphore::new(MAXIMUM_PARALLEL_PREPARATIONS)),
            schemas: Arc::default(),
        }
    }
}

impl ValidationResources {
    pub(super) async fn acquire(&self) -> Result<OwnedSemaphorePermit, AdminError> {
        self.validators
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| AdminError::unavailable("插件校验已停止"))
    }

    pub(super) fn try_acquire(&self) -> Result<OwnedSemaphorePermit, AdminError> {
        self.validators
            .clone()
            .try_acquire_owned()
            .map_err(|_| AdminError::unavailable("插件包校验繁忙，请稍后重试"))
    }

    pub(super) fn try_stage(&self) -> Option<OwnedSemaphorePermit> {
        self.staged_packages.clone().try_acquire_owned().ok()
    }
}

/// 制品摘要绑定不可变 schema；缓存不持有实例配置与敏感值
#[derive(Default)]
pub(crate) struct ConfigurationSchemas {
    validators: Mutex<BTreeMap<String, Arc<jsonschema::Validator>>>,
}

impl ConfigurationSchemas {
    fn get(
        &self,
        artifact: &str,
        schema: &serde_json::Value,
    ) -> Result<Arc<jsonschema::Validator>, AdminError> {
        if let Some(validator) = self
            .validators
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(artifact)
            .cloned()
        {
            return Ok(validator);
        }
        // 编译不占缓存锁，沿用安装时的离线校验规则
        let validator = Arc::new(crate::package::configuration_validator(schema)?);
        let mut validators = self
            .validators
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = validators.get(artifact) {
            return Ok(Arc::clone(existing));
        }
        // 与制品兼容性缓存保持同一容量，历史版本不无限延长编译结果寿命
        if validators.len() >= 128 {
            validators.pop_first();
        }
        validators.insert(artifact.to_owned(), Arc::clone(&validator));
        Ok(validator)
    }
}

pub(super) struct ValidatedConfiguration {
    pub(super) configuration: serde_json::Value,
    pub(super) state: PluginStateConfiguration,
    pub(super) bindings: BindingPlan,
}

pub(super) fn validate(
    instance: &PluginInstance,
    manifest: &Manifest,
    schemas: &ConfigurationSchemas,
) -> Result<ValidatedConfiguration, AdminError> {
    if instance.enabled && !instance.trusted_process {
        return Err(AdminError::invalid("插件制品尚未接受安装"));
    }
    let (configuration, ready) = prepare_configuration(
        instance,
        &manifest.configuration_schema,
        &manifest.secret_fields,
        schemas,
    )?;
    if instance.enabled && !ready {
        return Err(AdminError::invalid("请填写插件必填配置"));
    }
    Ok(ValidatedConfiguration {
        configuration,
        state: crate::package::state_configuration(manifest)?,
        bindings: BindingPlan::compile(manifest, &instance.bindings)?,
    })
}

pub(super) fn configuration_ready(
    instance: &PluginInstance,
    schema: &serde_json::Value,
    secret_fields: &BTreeSet<String>,
    schemas: &ConfigurationSchemas,
) -> Result<bool, AdminError> {
    prepare_configuration(instance, schema, secret_fields, schemas).map(|(_, ready)| ready)
}

fn prepare_configuration(
    instance: &PluginInstance,
    schema: &serde_json::Value,
    secret_fields: &BTreeSet<String>,
    schemas: &ConfigurationSchemas,
) -> Result<(serde_json::Value, bool), AdminError> {
    let mut configuration = instance
        .configuration
        .as_object()
        .cloned()
        .ok_or_else(|| AdminError::invalid("插件配置必须是对象"))?;
    for (name, value) in &instance.secrets {
        if !secret_fields.contains(name) || configuration.contains_key(name) {
            return Err(AdminError::invalid("插件敏感字段必须通过独立 secret 配置"));
        }
        configuration.insert(
            name.clone(),
            serde_json::Value::String(value.expose_secret().into()),
        );
    }
    if secret_fields
        .iter()
        .any(|field| instance.configuration.get(field).is_some())
    {
        return Err(AdminError::invalid("普通配置不能包含声明的敏感字段"));
    }
    let configuration = serde_json::Value::Object(configuration);
    let schema = schemas.get(&instance.artifact_sha256, schema)?;
    let mut ready = true;
    for error in schema.iter_errors(&configuration) {
        // 待配置只代表缺少必填值，不能借停用保存类型错误或非法配置
        if matches!(
            error.kind(),
            jsonschema::error::ValidationErrorKind::Required { .. }
        ) {
            ready = false;
        } else {
            return Err(configuration_error(&error));
        }
    }
    Ok((configuration, ready))
}

fn configuration_error(error: &jsonschema::ValidationError<'_>) -> AdminError {
    use jsonschema::error::ValidationErrorKind;

    // 校验库的 Display 会包含原值，敏感配置也参与校验，只返回字段路径和静态原因
    let mut path = error.instance_path().to_string();
    let reason = match error.kind() {
        ValidationErrorKind::AdditionalProperties { unexpected } => {
            if let Some(name) = unexpected.first() {
                path.push('/');
                path.push_str(&name.replace('~', "~0").replace('/', "~1"));
            }
            "目标版本不支持此字段"
        }
        ValidationErrorKind::Type { .. } => "类型不匹配",
        ValidationErrorKind::Enum { .. } => "不在允许的选项中",
        _ => "不符合字段要求",
    };
    let path: String = path
        .chars()
        .filter(|value| !value.is_control())
        .take(128)
        .collect();
    let field = if path.is_empty() { "根对象" } else { &path };
    AdminError::invalid(format!("插件配置 {field}：{reason}"))
}
