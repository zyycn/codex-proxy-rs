//! 校验插件请求头与响应头，并应用显式头部修改

use bytes::Bytes;
use gateway_core::engine::middleware::MiddlewareHeader;
use gateway_plugin_sdk::{
    PluginFault,
    call::middleware::{MiddlewareHeader as WireHeader, MiddlewareHeaderMutation},
};

use super::invalid;
use crate::model_headers::{HeaderBudget, MAX_HEADERS, check_header_size};

pub(super) fn apply_header_mutations(
    headers: &mut Vec<MiddlewareHeader>,
    mutations: &[MiddlewareHeaderMutation],
) -> Result<(), PluginFault> {
    // SDK 的完整替换会先删除原始集合，再追加新的集合
    if mutations.len() > MAX_HEADERS * 2 {
        return Err(invalid());
    }
    validate_headers(headers)?;
    for mutation in mutations {
        let (name, value) = match mutation {
            MiddlewareHeaderMutation::Remove { name } => (name, None),
            MiddlewareHeaderMutation::Append { name, value } => (name, Some(value)),
        };
        check_header_size(name, value.map_or(0, Vec::len)).map_err(|()| invalid())?;
        validate_header_name(name)?;
        match value {
            None => headers.retain(|header| !header.name().eq_ignore_ascii_case(name)),
            Some(value) => headers.push(MiddlewareHeader::new(
                name.clone(),
                Bytes::copy_from_slice(value),
            )),
        }
    }
    validate_headers(headers)
}

/// 保留完整 header 集合，只检查传输格式与资源大小
pub(super) fn validate_headers(headers: &[MiddlewareHeader]) -> Result<(), PluginFault> {
    let mut budget = HeaderBudget::new(headers.len()).map_err(|()| invalid())?;
    for header in headers {
        budget
            .consume(header.name(), header.value().len())
            .map_err(|()| invalid())?;
        validate_header_name(header.name())?;
        if header
            .value()
            .iter()
            .any(|byte| *byte != b'\t' && (*byte < b' ' || *byte == 0x7f))
        {
            return Err(invalid());
        }
    }
    Ok(())
}

pub(super) fn wire_headers(headers: &[MiddlewareHeader]) -> Result<Vec<WireHeader>, PluginFault> {
    validate_headers(headers)?;
    Ok(headers
        .iter()
        .map(|header| WireHeader {
            name: header.name().to_owned(),
            value: header.value().to_vec(),
        })
        .collect())
}

fn validate_header_name(name: &str) -> Result<(), PluginFault> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
    {
        return Err(invalid());
    }
    Ok(())
}
