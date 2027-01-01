//! 用同一份响应内容和用量生成 JSON 正文与流事件，按配置注入延迟或断流

use std::{io, time::Duration};

use futures::Stream;
use serde_json::{Value, json};
use tokio::time::sleep;

use super::batch::Turn;

impl Turn {
    pub(super) async fn response(&mut self) -> Value {
        wait(self.state.config.first_byte_ms).await;
        wait(self.state.config.first_token_ms).await;
        self.completed = true;
        self.final_response()
    }

    fn final_response(&self) -> Value {
        let config = &self.state.config;
        json!({
            "object":"response","id":format!("resp_{}",self.id),"model":self.model,"status":"completed",
            "output":[{"type":"message","id":format!("msg_{}",self.id),"role":"assistant","status":"completed",
                "content":[{"type":"output_text","text":self.state.text,"annotations":[]}]}],
            "usage":{"input_tokens":config.input_tokens,"output_tokens":config.output_tokens,
                "total_tokens":u64::from(config.input_tokens) + u64::from(config.output_tokens)}
        })
    }

    pub(super) fn frames(mut self) -> impl Stream<Item = io::Result<String>> {
        async_stream::try_stream! {
            let config = &self.state.config;
            wait(config.first_byte_ms).await;
            let item = format!("msg_{}",self.id);
            yield json!({"type":"response.created","sequence_number":0,"response":{
                "object":"response","id":format!("resp_{}",self.id),"model":self.model,"status":"in_progress","output":[]
            }}).to_string();
            yield json!({"type":"response.output_item.added","sequence_number":1,"output_index":0,
                "item":{"type":"message","id":item,"role":"assistant","status":"in_progress","content":[]}}).to_string();
            yield json!({"type":"response.content_part.added","sequence_number":2,"output_index":0,
                "content_index":0,"item_id":item,"part":{"type":"output_text","text":"","annotations":[]}}).to_string();
            for i in 0..config.chunks {
                wait(if i == 0 { config.first_token_ms } else { config.chunk_ms }).await;
                let start = i * config.bytes / config.chunks;
                let end = (i+1) * config.bytes / config.chunks;
                yield json!({"type":"response.output_text.delta","sequence_number":3+i,"output_index":0,
                    "content_index":0,"item_id":item,"delta":&self.state.text[start..end]}).to_string();
                if i+1 == config.interrupt_after {
                    tokio::task::yield_now().await;
                    Err(io::Error::from(io::ErrorKind::ConnectionAborted))?;
                }
            }
            let response = self.final_response();
            let output = &response["output"][0];
            yield json!({"type":"response.output_text.done","sequence_number":3+config.chunks,"output_index":0,
                "content_index":0,"item_id":item,"text":self.state.text}).to_string();
            yield json!({"type":"response.content_part.done","sequence_number":4+config.chunks,"output_index":0,
                "content_index":0,"item_id":item,"part":output["content"][0]}).to_string();
            yield json!({"type":"response.output_item.done","sequence_number":5+config.chunks,"output_index":0,
                "item":output}).to_string();
            yield json!({"type":"response.completed","sequence_number":6+config.chunks,"response":response}).to_string();
            self.completed = true;
            drop(self);
        }
    }
}

pub(super) async fn wait(ms: u64) {
    if ms != 0 {
        sleep(Duration::from_millis(ms)).await;
    }
}
