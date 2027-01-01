//! 父调用内的宿主服务入口，借用同一客户端的身份、剩余预算和取消信号

use super::HostClient;

macro_rules! domain {
    ($method:ident, $name:ident, $description:literal) => {
        #[doc = $description]
        #[derive(Clone, Copy)]
        pub struct $name<'a>(pub(super) &'a HostClient);

        impl HostClient {
            #[doc = $description]
            #[must_use]
            pub const fn $method(&self) -> $name<'_> {
                $name(self)
            }
        }
    };
}

domain!(accounts, Accounts, "账号事实、额度、运行状态与订阅");
domain!(credentials, Credentials, "受管账号凭据");
domain!(keys, Keys, "Client Key 身份、权限、分组与预算");
domain!(groups, Groups, "实例自有账号分组");
domain!(settings, Settings, "运行设置、画像、管理密钥与定价");
domain!(queues, Queues, "账号与 Key 的实时队列快照");
domain!(state, State, "实例私有状态");
domain!(models, Models, "模型目录与模型执行");
domain!(affinity, Affinity, "持久化会话亲和查询");
domain!(usage, Usage, "用量查询、维护与计价");
domain!(backups, Backups, "业务归档");
domain!(proxies, Proxies, "代理目录");
domain!(http, Http, "受管 HTTP 出站，不携带宿主管理身份");
domain!(upstream, Upstream, "已选账号的受管上游 HTTP 与 WebSocket");
domain!(
    endpoints,
    Endpoints,
    "自定义端点的 HTTP 正文与 WebSocket 消息"
);
domain!(admin, Admin, "宿主内部 HTTP 分派");
domain!(logs, Logs, "受管日志");
