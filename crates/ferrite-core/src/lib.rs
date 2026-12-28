//! Ferrite 코어: UI에 의존하지 않는 문서·편집·구문 분석 로직.

pub mod buffer;
pub mod cargo;
pub mod cmake;
pub mod console_link;
pub mod debug_config;
pub mod editorconfig;
pub mod egov_pmd;
pub mod expand;
pub mod files;
pub mod fold;
pub mod fs_ops;
pub mod git;
pub mod jsonc;
pub mod jsp;
pub mod project_search;
pub mod retry;
pub mod run;
pub mod sarif;
pub mod search;
pub mod settings;
pub mod syntax;
pub mod test_at;
pub mod test_report;
pub mod text_file;
pub mod vuln;
pub mod web;
