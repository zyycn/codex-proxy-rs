//! 输出管理端 OpenAPI 契约，供 Kubb、文档与兼容性检查共用

fn main() {
    println!("{}", gateway_api::admin_openapi());
}
