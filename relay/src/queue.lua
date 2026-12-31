local key = KEYS[1]
local op, now = ARGV[1], ARGV[2]
local max_count = 64
local max_payload = 64 * 1024
local max_total = 1024 * 1024
local header_size = 84
local frame_header = 68
local max_stamp = '18446744073709551615'

local function is_stamp(value)
    return value and #value == 20 and not value:find('[^0-9]') and value <= max_stamp
end

local function is_hex(value)
    return value and #value == 32 and not value:find('[^0-9a-f]')
end

if #KEYS ~= 1 or not is_stamp(now) then
    return redis.error_reply('ERR invalid queue arguments')
end

local deadline, id, token, payload, limit
if op == 'put' then
    deadline, id, token, payload = ARGV[3], ARGV[4], ARGV[5], ARGV[6]
    if #ARGV ~= 6 or not is_stamp(deadline) or deadline <= now or not is_hex(id)
        or not is_hex(token) or #payload > max_payload then
        return redis.error_reply('ERR invalid put arguments')
    end
elseif op == 'ack' then
    token = ARGV[3]
    if #ARGV ~= 3 or not is_hex(token) then
        return redis.error_reply('ERR invalid ack arguments')
    end
elseif op == 'peek_many' then
    limit = tonumber(ARGV[3])
    if #ARGV ~= 3 or not limit or limit < 1 or limit > 32 or limit % 1 ~= 0 then
        return redis.error_reply('ERR invalid peek arguments')
    end
elseif (op ~= 'peek' and op ~= 'prune') or #ARGV ~= 2 then
    return redis.error_reply('ERR invalid queue operation')
end

local records = redis.call('LRANGE', key, 0, max_count)
local count = #records
if count > max_count then
    return redis.error_reply('ERR invalid queue length')
end

local seen = {}
local previous_deadline = ''
local total_bytes, live_bytes, expired = 0, 0, 0
local existing
for index, record in ipairs(records) do
    local stamp = record:sub(1, 20)
    local record_id = record:sub(21, 52)
    local record_token = record:sub(53, header_size)
    local size = #record - header_size
    if not is_stamp(stamp) or stamp < previous_deadline or not is_hex(record_id)
        or not is_hex(record_token) or size > max_payload or seen[record_id] then
        return redis.error_reply('ERR invalid queue record')
    end
    seen[record_id] = true
    previous_deadline = stamp
    total_bytes = total_bytes + size
    if total_bytes > max_total then
        return redis.error_reply('ERR invalid queue size')
    end
    if stamp <= now then
        expired = index
    else
        live_bytes = live_bytes + size
        if record_id == id then
            existing = record
        end
    end
end

local function trim(prefix)
    if prefix > 0 then
        redis.call('LTRIM', key, prefix, -1)
    end
end

if op == 'put' then
    if existing then
        trim(expired)
        if existing:sub(header_size + 1) == payload then
            return {'duplicate'}
        end
        return {'conflict'}
    end
    if count - expired >= max_count or live_bytes + #payload > max_total then
        trim(expired)
        return {'full'}
    end
    if previous_deadline > deadline then
        deadline = previous_deadline
    end
    trim(expired)
    redis.call('RPUSH', key, deadline .. id .. token .. payload)
    return {'created'}
end

local head = records[expired + 1]
if op == 'ack' then
    for index = expired + 1, count do
        if records[index]:sub(53, header_size) == token then
            trim(index)
            return {'acknowledged'}
        end
    end
    trim(expired)
    return {'missing'}
end

trim(expired)
if op == 'prune' then
    return {'pruned'}
end
if not head then
    return {'empty'}
end
if op == 'peek_many' then
    local reply, bytes = {'messages'}, 0
    for index = expired + 1, math.min(count, expired + limit) do
        local record = records[index]
        bytes = bytes + #record - header_size + frame_header
        if bytes > max_total and #reply > 1 then
            break
        end
        reply[#reply + 1] = record:sub(21, 52)
        reply[#reply + 1] = record:sub(53, header_size)
        reply[#reply + 1] = record:sub(header_size + 1)
    end
    return reply
end
return {'message', head:sub(21, 52), head:sub(53, header_size), head:sub(header_size + 1)}
