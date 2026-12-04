//! 本地持久化存储层：密钥密封、Schema v1..v19 迁移与 SQLite 仓储。

pub mod migrations;
pub mod repository;
pub mod sealing;
