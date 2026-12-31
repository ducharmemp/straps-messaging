use std::{collections::BTreeMap, time::Duration};

use redis::{ErrorKind, FromRedisValue, RedisError, aio::MultiplexedConnection};
use tokio::time::timeout;

const BACKEND_TIMEOUT: Duration = Duration::from_secs(2);
const TTL_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const REGISTRY_KEY: &str = "straps-relay:v1:registry";
const QUEUE_PREFIX: &str = "straps-relay:v1:queue:";
const SLOT_PREFIX: &str = "straps-relay:v1:slot:";
pub(crate) const SLOTS: u8 = 16;
const STAMP_LEN: usize = 20;
const SLOT_HEADER: usize = STAMP_LEN + 32;
const QUEUE_SCRIPT: &str = include_str!("queue.lua");
const REGISTER_SCRIPT: &str = r#"
local key = KEYS[1]
local init = ARGV[1] == 'init'
if #KEYS ~= 1 or (not init and ARGV[1] ~= 'check') or #ARGV % 2 ~= 1 then
    return redis.error_reply('ERR invalid relay registry arguments')
end

local desired = {}
for i = 2, #ARGV, 2 do
    local field = ARGV[i]
    if field:sub(1, 6) ~= 'route:' or #field == 6 or desired[field] then
        return redis.error_reply('ERR invalid relay registry route')
    end
    desired[field] = ARGV[i + 1]
end

local ttl = redis.call('TTL', key)
local changes = {}
if init then
    if ttl ~= -2 then
        return redis.error_reply('ERR relay registry already exists')
    end
    local cursor = '0'
    for _ = 1, 64 do
        local page = redis.call('SCAN', cursor, 'COUNT', 1)
        if type(page) ~= 'table' or #page ~= 2 or type(page[1]) ~= 'string' or type(page[2]) ~= 'table' then
            return redis.error_reply('ERR unexpected relay database scan reply')
        end
        if #page[2] ~= 0 then
            return redis.error_reply('ERR relay initialization requires an empty database')
        end
        cursor = page[1]
        if cursor == '0' then
            break
        end
    end
    if cursor ~= '0' then
        return redis.error_reply('ERR could not establish that the relay database is empty')
    end
    changes = {'schema', '1'}
else
    if ttl ~= -1 or redis.call('HGET', key, 'schema') ~= '1' then
        return redis.error_reply('ERR relay registry missing or invalid')
    end
    local current = redis.call('HGETALL', key)
    for i = 1, #current, 2 do
        local field, value = current[i], current[i + 1]
        if field ~= 'schema' then
            if desired[field] == nil or desired[field] ~= value then
                return redis.error_reply('ERR relay registry would omit or remap a route')
            end
            desired[field] = nil
        end
    end
end

for i = 2, #ARGV, 2 do
    local field = ARGV[i]
    if desired[field] ~= nil then
        changes[#changes + 1] = field
        changes[#changes + 1] = desired[field]
    end
end
if #changes > 0 then
    redis.call('HSET', key, unpack(changes))
end
return 1
"#;

pub(crate) type Registry = BTreeMap<String, String>;

const REGISTRY_READ: &str = r#"
local key = KEYS[1]
if redis.call('TTL', key) ~= -1 or redis.call('HLEN', key) > 100 then
    return redis.error_reply('ERR invalid relay registry')
end
local fields = redis.call('HKEYS', key)
for _, field in ipairs(fields) do
    if #field > 64 or redis.call('HSTRLEN', key, field) > 65536 then
        return redis.error_reply('ERR oversized relay registry field')
    end
end
return redis.call('HGETALL', key)
"#;

const REGISTRY_CAS: &str = r#"
local key, count = KEYS[1], tonumber(ARGV[1])
if redis.call('TTL', key) ~= -1 or redis.call('HLEN', key) ~= count then return 0 end
for i = 2, 2*count+1, 2 do
    if redis.call('HGET', key, ARGV[i]) ~= ARGV[i+1] then return 0 end
end
redis.call('HSET', key, unpack(ARGV, 2*count+2))
return 1
"#;
#[derive(Clone)]
pub struct Store {
    connection: MultiplexedConnection,
    #[cfg(test)]
    pub(crate) lose_commit_reply: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

pub enum Operation<'a> {
    Put {
        id: &'a str,
        token: &'a str,
        payload: &'a [u8],
    },
    Peek,
    PeekMany(u8),
    Ack(&'a str),
    Prune,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Frame {
    pub id: String,
    pub token: String,
    pub payload: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct SlotEntry {
    pub n: u8,
    pub id: String,
    pub age: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Created,
    Duplicate,
    Conflict,
    Full,
    Empty,
    Message {
        id: String,
        token: String,
        payload: Vec<u8>,
    },
    Messages(Vec<Frame>),
    Acknowledged,
    Missing,
    Pruned,
}

impl Store {
    pub async fn connect(url: &str) -> Result<Self, RedisError> {
        let client = redis::Client::open(url)?;
        let connection = timeout(BACKEND_TIMEOUT, client.get_multiplexed_async_connection())
            .await
            .map_err(|_| backend_timeout())??;
        Ok(Self {
            connection,
            #[cfg(test)]
            lose_commit_reply: Default::default(),
        })
    }

    pub async fn register(
        &self,
        desired: &BTreeMap<String, String>,
        init: bool,
    ) -> Result<(), RedisError> {
        let mut command = eval(REGISTER_SCRIPT, REGISTRY_KEY);
        command.arg(if init { "init" } else { "check" });
        for (route, mapping) in desired {
            command.arg(format!("route:{route}")).arg(mapping);
        }
        match self.query::<i64>(&command).await? {
            1 => Ok(()),
            _ => Err(invalid_reply()),
        }
    }

    pub(crate) async fn registry(&self) -> Result<Registry, String> {
        self.query(&eval(REGISTRY_READ, REGISTRY_KEY))
            .await
            .map_err(|_| "cannot read relay registry".into())
    }

    pub(crate) async fn commit(&self, old: &Registry, new: &Registry) -> Result<bool, String> {
        let mut cmd = eval(REGISTRY_CAS, REGISTRY_KEY);
        cmd.arg(old.len());
        for (k, v) in old {
            cmd.arg(k).arg(v);
        }
        for (k, v) in new {
            if old.get(k) != Some(v) {
                cmd.arg(k).arg(v);
            }
        }
        let reply = self.query::<i64>(&cmd).await;
        #[cfg(test)]
        let reply = if self
            .lose_commit_reply
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            Err(backend_timeout())
        } else {
            reply
        };
        match reply {
            Ok(1) => Ok(true),
            Ok(0) => Ok(false),
            _ => {
                if self.registry().await? == *new {
                    Ok(true)
                } else {
                    Err("relay registry commit not confirmed".into())
                }
            }
        }
    }
    pub async fn apply(
        &self,
        route: &str,
        op: Operation<'_>,
        now_ms: u64,
    ) -> Result<Outcome, RedisError> {
        let mut command = eval(QUEUE_SCRIPT, &format!("{QUEUE_PREFIX}{route}"));
        let now = format!("{now_ms:020}");
        match op {
            Operation::Put { id, token, payload } => {
                let deadline = now_ms.checked_add(TTL_MS).ok_or_else(|| {
                    RedisError::from((ErrorKind::ClientError, "relay deadline exceeds u64"))
                })?;
                command
                    .arg("put")
                    .arg(now)
                    .arg(format!("{deadline:020}"))
                    .arg(id)
                    .arg(token)
                    .arg(payload);
            }
            Operation::Peek => {
                command.arg("peek").arg(now);
            }
            Operation::PeekMany(limit) => {
                command.arg("peek_many").arg(now).arg(limit);
            }
            Operation::Ack(token) => {
                command.arg("ack").arg(now).arg(token);
            }
            Operation::Prune => {
                command.arg("prune").arg(now);
            }
        }
        let reply: Vec<Vec<u8>> = self.query(&command).await?;
        decode(reply)
    }

    pub async fn put_slot(
        &self,
        route: &str,
        n: u8,
        id: &str,
        payload: &[u8],
        now_ms: u64,
    ) -> Result<(), RedisError> {
        let deadline = now_ms.checked_add(TTL_MS).ok_or_else(|| {
            RedisError::from((ErrorKind::ClientError, "relay deadline exceeds u64"))
        })?;
        let mut value = format!("{deadline:0width$}{id}", width = STAMP_LEN).into_bytes();
        value.extend_from_slice(payload);
        let mut command = redis::cmd("SET");
        command
            .arg(slot_key(route, n))
            .arg(value)
            .arg("PX")
            .arg(TTL_MS);
        self.query::<()>(&command).await
    }

    pub async fn get_slot(
        &self,
        route: &str,
        n: u8,
        now_ms: u64,
    ) -> Result<Option<(String, Vec<u8>)>, RedisError> {
        let mut command = redis::cmd("GET");
        command.arg(slot_key(route, n));
        let Some(value) = self.query::<Option<Vec<u8>>>(&command).await? else {
            return Ok(None);
        };
        decode_slot(value, now_ms)
    }

    pub async fn list_slots(&self, route: &str, now_ms: u64) -> Result<Vec<SlotEntry>, RedisError> {
        let mut pipeline = redis::pipe();
        for n in 0..SLOTS {
            pipeline
                .cmd("GETRANGE")
                .arg(slot_key(route, n))
                .arg(0)
                .arg(SLOT_HEADER - 1);
        }
        let mut connection = self.connection.clone();
        let heads: Vec<Vec<u8>> = timeout(BACKEND_TIMEOUT, pipeline.query_async(&mut connection))
            .await
            .map_err(|_| backend_timeout())??;
        if heads.len() != usize::from(SLOTS) {
            return Err(invalid_reply());
        }
        let mut entries = Vec::new();
        for (n, head) in (0..SLOTS).zip(heads) {
            if head.is_empty() {
                continue;
            }
            let (deadline, id) = slot_head(&head)?;
            if deadline > now_ms {
                let written = deadline.checked_sub(TTL_MS).ok_or_else(invalid_reply)?;
                entries.push(SlotEntry {
                    n,
                    id,
                    age: now_ms.saturating_sub(written) / 1000,
                });
            }
        }
        Ok(entries)
    }

    async fn query<T: FromRedisValue>(&self, command: &redis::Cmd) -> Result<T, RedisError> {
        let mut connection = self.connection.clone();
        timeout(BACKEND_TIMEOUT, command.query_async(&mut connection))
            .await
            .map_err(|_| backend_timeout())?
    }
}

fn eval(script: &str, key: &str) -> redis::Cmd {
    let mut command = redis::cmd("EVAL");
    command.arg(script).arg(1).arg(key);
    command
}

fn slot_key(route: &str, n: u8) -> String {
    format!("{SLOT_PREFIX}{route}:{n}")
}

fn decode(reply: Vec<Vec<u8>>) -> Result<Outcome, RedisError> {
    let mut parts = reply.into_iter();
    let status = parts.next().ok_or_else(invalid_reply)?;
    let outcome = match status.as_slice() {
        b"created" => Outcome::Created,
        b"duplicate" => Outcome::Duplicate,
        b"conflict" => Outcome::Conflict,
        b"full" => Outcome::Full,
        b"empty" => Outcome::Empty,
        b"message" => Outcome::Message {
            id: String::from_utf8(parts.next().ok_or_else(invalid_reply)?)
                .map_err(|_| invalid_reply())?,
            token: String::from_utf8(parts.next().ok_or_else(invalid_reply)?)
                .map_err(|_| invalid_reply())?,
            payload: parts.next().ok_or_else(invalid_reply)?,
        },
        b"messages" => {
            let mut frames = Vec::new();
            while let Some(id) = parts.next() {
                frames.push(Frame {
                    id: String::from_utf8(id).map_err(|_| invalid_reply())?,
                    token: String::from_utf8(parts.next().ok_or_else(invalid_reply)?)
                        .map_err(|_| invalid_reply())?,
                    payload: parts.next().ok_or_else(invalid_reply)?,
                });
            }
            if frames.is_empty() {
                return Err(invalid_reply());
            }
            Outcome::Messages(frames)
        }
        b"acknowledged" => Outcome::Acknowledged,
        b"missing" => Outcome::Missing,
        b"pruned" => Outcome::Pruned,
        _ => return Err(invalid_reply()),
    };
    if parts.next().is_some() {
        return Err(invalid_reply());
    }
    Ok(outcome)
}

fn slot_head(value: &[u8]) -> Result<(u64, String), RedisError> {
    if value.len() < SLOT_HEADER {
        return Err(invalid_reply());
    }
    let stamp = std::str::from_utf8(&value[..STAMP_LEN]).map_err(|_| invalid_reply())?;
    let id = std::str::from_utf8(&value[STAMP_LEN..SLOT_HEADER]).map_err(|_| invalid_reply())?;
    if !stamp.bytes().all(|byte| byte.is_ascii_digit())
        || !id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(invalid_reply());
    }
    Ok((stamp.parse().map_err(|_| invalid_reply())?, id.to_owned()))
}

pub(crate) fn decode_slot(
    mut value: Vec<u8>,
    now_ms: u64,
) -> Result<Option<(String, Vec<u8>)>, RedisError> {
    if value.len() <= SLOT_HEADER || value.len() - SLOT_HEADER > crate::MAX_ENVELOPE {
        return Err(invalid_reply());
    }
    let (deadline, id) = slot_head(&value)?;
    if deadline <= now_ms {
        return Ok(None);
    }
    Ok(Some((id, value.split_off(SLOT_HEADER))))
}

fn invalid_reply() -> RedisError {
    RedisError::from((ErrorKind::TypeError, "invalid relay backend reply"))
}

fn backend_timeout() -> RedisError {
    std::io::Error::new(std::io::ErrorKind::TimedOut, "relay backend timeout").into()
}
