//! 当前实例的私有状态读写，沿用宿主命名空间及版本约束

use super::{State, callback::resource_methods};
use crate::call::host;

impl State<'_> {
    resource_methods! {
        /// 读取当前记录，键不存在时返回空记录
        fn get(request: host::StateGetRequest) -> host::StateGetResult
            = control_call(host::STATE_GET);

        /// 创建记录或按指定版本更新，冲突时不重试
        fn put(request: host::StatePutRequest) -> host::StatePutResult
            = control_call(host::STATE_PUT);

        /// 按指定版本删除记录
        fn delete(request: host::StateDeleteRequest) -> host::StateDeleteResult
            = control_call(host::STATE_DELETE);
    }
}
