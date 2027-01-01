//! 准备数据库基准数据并根据请求分布计算原生可见范围

use chrono::{NaiveTime, TimeDelta, Utc};
use gateway_store::postgres::{ObservabilityRange, PgRequestAnalyticsRepository};
use sqlx::PgPool;

use crate::Result;

const SEED_BATCH: u32 = 10_000;

pub(super) struct Dataset {
    pub(super) range: ObservabilityRange,
    pub(super) mixed: bool,
    rows: u32,
}

impl Dataset {
    pub(super) async fn prepare(
        pool: &PgPool,
        worker: &PgRequestAnalyticsRepository,
        name: &str,
        rows: u32,
    ) -> Result<Self> {
        let end = Utc::now().date_naive().and_time(NaiveTime::MIN).and_utc();
        let data = Self {
            range: ObservabilityRange::new(end - TimeDelta::days(1), end)?,
            mixed: name == "mixed",
            rows,
        };
        sqlx::raw_sql(include_str!("../../datasets/database/seed.sql"))
            .execute(pool)
            .await?;
        if data.mixed {
            sqlx::raw_sql(include_str!("../../datasets/database/mixed.sql"))
                .execute(pool)
                .await?;
        }
        sqlx::query(include_str!("../../datasets/database/members.sql"))
            .execute(pool)
            .await?;
        // 先结束空库的历史回填，防止与增量队列重复投影同一批数据
        worker.maintain(1000).await?;
        let mut offset = 0;
        while offset < rows {
            let size = (rows - offset).min(SEED_BATCH);
            data.insert(pool, offset, size).await?;
            offset += size;
            let mut pending = u64::from(size);
            while pending > 0 {
                let processed = worker.maintain(1000).await?.projected_requests;
                if processed == 0 {
                    return Err("增量投影停止推进".into());
                }
                pending = pending
                    .checked_sub(processed)
                    .ok_or("增量投影数量超出预期")?;
            }
            if offset.is_multiple_of(100_000) || offset == rows {
                eprintln!("已投影 {offset}/{rows}");
            }
        }
        let state = worker.status().await?;
        if state.building || state.pending_requests != 0 || state.pending_buckets != 0 {
            return Err("分析投影未收敛".into());
        }
        sqlx::query("analyze").execute(pool).await?;
        Ok(data)
    }

    async fn insert(&self, pool: &PgPool, offset: u32, size: u32) -> Result<()> {
        sqlx::query(include_str!("../../datasets/database/requests.sql"))
            .bind(i64::from(offset))
            .bind(i64::from(offset) + i64::from(size) - 1)
            .bind(self.mixed)
            .bind(self.range.start)
            .bind(i64::from(self.rows))
            .execute(pool)
            .await?;
        Ok(())
    }

    pub(super) async fn queue_projections(&self, pool: &PgPool, extra: u32) -> Result<u64> {
        for i in (0..extra).step_by(SEED_BATCH as usize) {
            self.insert(pool, self.rows + i, (extra - i).min(SEED_BATCH))
                .await?;
        }
        Ok(u64::from(self.rows) + u64::from(extra))
    }

    pub(super) fn visible(&self) -> u32 {
        if self.mixed {
            self.rows.div_ceil(2)
        } else {
            self.rows
        }
    }

    // 每组首对命中筛选，混合数据只计入偶数行
    pub(super) fn matching(&self, period: u32) -> u32 {
        self.rows.div_ceil(2).div_ceil(period)
            + if self.mixed {
                0
            } else {
                (self.rows / 2).div_ceil(period)
            }
    }

    pub(super) fn before_minute(&self, minute: u64) -> u64 {
        (u64::from(self.rows) * minute).div_ceil(if self.mixed { 2880 } else { 1440 })
    }
}

pub(super) async fn seed_bindings(pool: &PgPool, expired: u32) -> Result<()> {
    for from in (0..=expired).step_by(SEED_BATCH as usize) {
        sqlx::query(include_str!("../../datasets/database/bindings.sql"))
            .bind(i64::from(from))
            .bind(i64::from((from + SEED_BATCH - 1).min(expired)))
            .execute(pool)
            .await?;
    }
    Ok(())
}
