create table provider_quota_warmup_redemptions (
    account_id text not null references provider_accounts(id) on delete cascade,
    redeem_request_id uuid not null,
    credit_id text,
    primary key (account_id, redeem_request_id),
    unique (account_id, credit_id)
);
