//! 备份存储适配器的测试入口

mod gcs;
#[cfg(target_os = "linux")]
mod pg_dump;
mod s3;
