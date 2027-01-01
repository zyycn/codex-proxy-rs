//! 只读查询已有的 Provider 亲和关系

use super::{Affinity, callback::resource_methods};
use crate::call::host;

impl Affinity<'_> {
    resource_methods! {
        /// 返回账号偏好，执行时仍须复核资格与租约
        fn lookup(request: host::AffinityLookupRequest) -> host::AffinityLookupResult
            = control_call(host::AFFINITY_LOOKUP);
    }
}
