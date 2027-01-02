-- 按平台和任务分别领取计划时刻，保留已有 OpenAI 预热进度
create table provider_task_cursors (
    provider text not null,
    task text not null,
    last_slot timestamptz not null,
    primary key (provider, task)
);

insert into provider_task_cursors (provider, task, last_slot)
select 'openai', 'warmup', account_warmup_cursor from runtime_settings
where account_warmup_cursor is not null;

alter table runtime_settings drop column account_warmup_cursor;
