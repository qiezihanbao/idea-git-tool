//! Subversion (SVN) 后端：调用系统 `svn` CLI（最低 1.10），全部解析走 `--xml --non-interactive`。

pub mod ops;
pub mod runner;
pub mod xml;

pub use ops::{SvnBackend, checkout_svn_repository};
pub use runner::{
    SvnExecutable, SvnInfo, SvnInstallPlan, SvnVersion, install_svn_cli, set_svn_credentials,
    set_svn_executable, svn_candidates, svn_info, svn_info_at, svn_install_plan,
};
pub use xml::{SvnProperty, SvnWcInfo};
