//! 插件管理 HTTP 路由的组合入口与共用请求类型

use gateway_admin::model::problem::CommonError;
mod artifacts;
mod catalog;
mod distribution;
mod instances;
mod management;

pub(super) use management::{model_router, public_router};

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema, utoipa::IntoParams), schema(as = PluginIdRequest), into_params(parameter_in = Query))]
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct IdRequest {
    id: String,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct PluginMutationResponse {
    config_revision: u64,
}

pub(super) fn router<S: crate::SessionState + Clone + Send + Sync + 'static>() -> axum::Router<S> {
    artifacts::router()
        .merge(catalog::router())
        .merge(distribution::router())
        .merge(instances::router())
        .merge(management::router())
}

fn body_error(error: axum::extract::rejection::BytesRejection) -> super::AdminError {
    if error.status() == axum::http::StatusCode::PAYLOAD_TOO_LARGE {
        CommonError::PayloadTooLarge.into()
    } else {
        CommonError::InvalidBody.into()
    }
}

#[cfg(feature = "openapi")]
pub(crate) fn openapi() -> utoipa::openapi::OpenApi {
    #[derive(utoipa::OpenApi)]
    #[openapi(paths(
        artifacts::uninstall,
        artifacts::list,
        artifacts::icon,
        artifacts::upload,
        artifacts::verify_upload,
        artifacts::accept,
        artifacts::remove,
        catalog::list,
        catalog::detail,
        catalog::runtime,
        distribution::update_sources,
        distribution::change_update_source,
        distribution::query,
        distribution::check_update,
        distribution::install,
        distribution::verify,
        distribution::credentials,
        distribution::create_credential,
        distribution::remove_credential,
        instances::list,
        instances::create,
        instances::configure,
        instances::rollback,
        instances::switch_version,
        instances::version_plan,
        instances::rollback_plan,
        instances::disable,
        instances::remove,
        management::views,
        management::start_callback,
        management::handle,
        management::resources,
        management::resource,
        management::public_resource,
        management::callback,
        management::model_responses
    ))]
    struct Api;
    let mut api = <Api as utoipa::OpenApi>::openapi();
    management::describe_bridge(&mut api);
    describe_binding_outputs(&mut api);
    api
}

// 两种绑定的写入模式内联保留 Serde 默认值。读取时只有未设置的 event 会跳过序列化。
#[cfg(feature = "openapi")]
fn describe_binding_outputs(api: &mut utoipa::openapi::OpenApi) {
    use gateway_admin::model::plugins::{
        distribution::PluginSourceBinding, instances::PluginCapabilityBinding,
    };
    use utoipa::{
        ToSchema,
        openapi::{RefOr, Schema},
    };

    fn complete(schema: &mut RefOr<Schema>) {
        match schema {
            RefOr::T(Schema::Object(object)) => {
                object.required = object
                    .properties
                    .keys()
                    .filter(|name| *name != "event")
                    .cloned()
                    .collect();
                if let Some(policy) = object.properties.get_mut("policy") {
                    complete(policy);
                }
            }
            RefOr::T(Schema::OneOf(variants)) => variants.items.iter_mut().for_each(complete),
            _ => unreachable!("插件绑定输出必须是对象或带标签的枚举"),
        }
    }

    let schemas = &mut api.components.as_mut().expect("插件类型").schemas;
    for name in [PluginCapabilityBinding::name(), PluginSourceBinding::name()] {
        complete(schemas.get_mut(name.as_ref()).expect("插件绑定视图"));
    }
}
