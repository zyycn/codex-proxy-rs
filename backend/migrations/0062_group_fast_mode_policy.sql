alter table account_groups
    add column fast_mode_policy text not null default 'add'
    check (fast_mode_policy in ('add', 'override'));
