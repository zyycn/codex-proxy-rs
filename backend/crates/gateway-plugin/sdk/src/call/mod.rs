//! 按业务职责组织的跨进程调用数据，不依赖网关领域类型

pub mod catalog;
pub mod data;
pub mod frontend_authentication;
pub mod host;
pub mod key_budgets;
pub mod management;
pub mod middleware;
pub mod model;
pub mod observation;
pub mod policy;
pub mod provider;
pub mod queues;
pub mod registration;
pub mod resources;
pub mod upstream_adapter;

pub mod services;
