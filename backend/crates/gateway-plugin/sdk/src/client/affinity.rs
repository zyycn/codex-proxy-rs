//! 只读查询已有的 Provider 亲和关系

use super::{Affinity, callback::control_call};
use crate::{PluginFault, call::host};

impl Affinity<'_> {
    /// 返回账号偏好，执行时仍须复核资格与租约
    pub async fn lookup(
        self,
        request: host::AffinityLookupRequest,
    ) -> Result<host::AffinityLookupResult, PluginFault> {
        control_call(self.0, host::AFFINITY_LOOKUP, request).await
    }
}
