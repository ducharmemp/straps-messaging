use std::{collections::BTreeMap, time::Duration};

use redis::{ErrorKind, FromRedisValue, RedisError, aio::MultiplexedConnection};
use tokio::time::timeout;

const BACKEND_TIMEOUT: Duration = Duration::from_secs(2);
const TTL_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const REGISTRY_KEY: &str = "straps-relay:v1:registry";
const QUEUE_PREFIX: &str = "straps-relay:v1:queue:";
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

#[derive(Clone)]
pub struct Store {
    connection: MultiplexedConnection,
}

pub enum Operation<'a> {
    Put {
        id: &'a str,
        token: &'a str,
        payload: &'a [u8],
    },
    Peek,
    Ack(&'a str),
    Prune,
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
        Ok(Self { connection })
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

fn invalid_reply() -> RedisError {
    RedisError::from((ErrorKind::TypeError, "invalid relay backend reply"))
}

fn backend_timeout() -> RedisError {
    std::io::Error::new(std::io::ErrorKind::TimedOut, "relay backend timeout").into()
}
