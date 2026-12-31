local M = {}
local send_limit = 64
local send_bytes = 900000
local stream_limit = 524288
local open_limit = 16
local text_limit = 8192
local queue_limit = 4096
local queue_bytes = 8 * 1024 * 1024
local notice_ms = 60000
local retry_first_ms = 5000
local retry_limit_ms = 300000
local kept_types = { ['session.info'] = true, ['session.prompt'] = true, ['session.closed'] = true }
local roles = { user = true, assistant = true, agent = true }
local kinds = { permission = true, question = true }

local function strings(list)
  if type(list) ~= 'table' or not vim.islist(list) then return false end
  for _, item in ipairs(list) do
    if type(item) ~= 'string' then return false end
  end
  return true
end

function M.new(io)
  local adapter = { active = io.active }
  local pending, registered, queue = {}, {}, {}
  local reported, parents, prompted = {}, {}, {}
  local busy, failing, relay_down = false, nil, false
  local retry_ms = retry_first_ms
  local opened = 0
  local queued_bytes, dropped, drop_reported, drop_timer, stalled = 0, 0, nil, false, false
  local flight = {}

  local function live(buf)
    return type(buf) == 'number' and buf > 0 and vim.api.nvim_buf_is_loaded(buf) and vim.b[buf].straps_session == true
  end

  local function unregistered(item)
    local thread = item.record.thread
    return thread ~= nil and not registered[thread] and live(item.buf)
  end

  local function batch()
    local items, held, bytes = {}, {}, 2
    for _, item in ipairs(queue) do
      if #items == send_limit then break end
      local record = item.record
      local thread = record.thread
      local parent = record.type == 'session.info' and record.body.parent or nil
      if thread and (held[thread] or (parent and held[parent]) or unregistered(item)) then
        held[thread] = true
      elseif item.alone then
        if #items == 0 then items[1] = item end
        break
      elseif #items > 0 and bytes + item.size + 1 > send_bytes then
        break
      else
        items[#items + 1] = item
        bytes = bytes + item.size + 1
      end
    end
    return items
  end

  local function session_name(item)
    if live(item.buf) then return io.title(item.buf) end
    return item.record.thread or 'no session'
  end

  local function forget(sent)
    queue = vim.tbl_filter(function(item) return not sent[item] end, queue)
    queued_bytes = 0
    for _, item in ipairs(queue) do queued_bytes = queued_bytes + item.size end
  end

  local function oldest(match)
    for index, item in ipairs(queue) do
      if not flight[item] and match(item.record.type) then return index end
    end
  end

  local function report_drops()
    io.warn(dropped .. (dropped == 1 and ' queued record' or ' queued records') .. ' for the phone dropped, oldest session messages first,'
      .. ' because more than 4,096 records or 8 MiB waited in Neovim.')
    dropped, drop_timer, drop_reported = 0, false, io.clock()
  end

  local function evict()
    while #queue > queue_limit or queued_bytes > queue_bytes do
      local index = oldest(function(kind) return kind == 'session.message' end)
        or oldest(function(kind) return not kept_types[kind] end) or oldest(function() return true end)
      if not index then break end
      local item = table.remove(queue, index)
      queued_bytes = queued_bytes - item.size
      if item.record.type == 'session.info' then reported[item.buf] = nil end
      if item.record.type == 'session.prompt' then pending[item.record.body.request] = nil end
      dropped = dropped + 1
    end
    if dropped == 0 or drop_timer then return end
    drop_timer = true
    local wait = drop_reported and drop_reported + notice_ms - io.clock() or 0
    if wait > 0 then vim.defer_fn(report_drops, wait) else vim.schedule(report_drops) end
  end

  local function drain()
    if busy or not io.active() then return end
    local items = batch()
    if #items == 0 then return end
    busy = true
    local function failed(reason)
      if reason == failing then
        retry_ms = math.min(retry_ms * 2, retry_limit_ms)
      else
        retry_ms = retry_first_ms
        io.warn('Session sync send failed. Retrying: ' .. reason)
      end
      failing, flight = reason, {}
      vim.defer_fn(function() busy = false; drain() end, retry_ms)
    end
    local records, sent = {}, {}
    for i, item in ipairs(items) do records[i], sent[item] = item.record, true end
    flight = sent
    local function refused(reason)
      flight = {}
      if #items > 1 then
        for _, item in ipairs(items) do item.alone = true end
      else
        forget(sent)
        io.warn('The helper refused a ' .. items[1].record.type .. ' record for ' .. session_name(items[1])
          .. ', and the phone does not receive it: ' .. reason)
      end
      busy = false
      drain()
    end
    io.run('send', vim.json.encode(records), function(output)
      local ok, receipt = pcall(vim.json.decode, output)
      local queued = ok and type(receipt) == 'table' and receipt.status == 'queued'
      if not queued and not (ok and type(receipt) == 'table' and receipt.status == 'sent') then return failed('Invalid send receipt') end
      forget(sent)
      flight = {}
      if queued and not relay_down then
        io.warn('The relay did not accept session records (' .. tostring(receipt.error) .. '). The helper keeps them and retries in order.')
      end
      busy, failing, relay_down = false, nil, queued
      drain()
    end, function(reason, code)
      if code == 2 then return refused(reason) end
      failed(reason)
    end)
  end

  local function enqueue(buf, kind, body, thread)
    local record = { type = kind, id = io.id(), thread = thread, at = io.now(), body = body }
    local size = #vim.json.encode(record)
    if size + 2 > stream_limit then return nil end
    queue[#queue + 1] = { buf = buf, record = record, size = size, queued = io.clock() }
    queued_bytes = queued_bytes + size
    evict()
    return record
  end

  local function parent_thread(buf)
    local parent = vim.b[buf].straps_parent
    if live(parent) then
      local id = io.thread(parent)
      parents[buf] = id ~= io.thread(buf) and id or nil
    end
    return parents[buf]
  end

  local function announce(buf, seen, first)
    if not live(buf) or seen[buf] or not (first or reported[buf]) then return end
    seen[buf] = true
    local parent = vim.b[buf].straps_parent
    if live(parent) then announce(parent, seen, true) end
    local info = { title = io.title(buf), parent = parent_thread(buf) }
    if vim.deep_equal(reported[buf], info) then return end
    reported[buf] = info
    enqueue(buf, 'session.info', info, io.thread(buf))
  end

  local function add(buf, thread, kind, body)
    announce(buf, {}, true)
    return enqueue(buf, kind, body, thread)
  end

  local function oversized(kind)
    io.warn('A ' .. kind .. ' record over 524,288 encoded bytes was not sent to the phone.')
  end

  local function publish(buf, kind, body)
    local thread = io.thread(buf)
    local record = add(buf, thread, kind, body)
    if record and not registered[thread] then io.refresh() end
    drain()
    return record
  end

  function adapter.register(bufs)
    local seen, listed = {}, {}
    for _, buf in ipairs(bufs) do
      listed[buf] = true
      announce(buf, seen, false)
    end
    for buf in pairs(reported) do if not listed[buf] then reported[buf] = nil end end
    for buf in pairs(parents) do if not listed[buf] then parents[buf] = nil end end
    for buf in pairs(prompted) do if not listed[buf] then prompted[buf] = nil end end
  end

  function adapter.synced(sessions)
    registered, stalled = {}, false
    for _, session in ipairs(sessions) do registered[session.thread] = true end
    drain()
  end

  function adapter.sync_failed(reason)
    if stalled then return end
    local waiting, longest, now = 0, 0, io.clock()
    for _, item in ipairs(queue) do
      if unregistered(item) then
        waiting = waiting + 1
        longest = math.max(longest, now - item.queued)
      end
    end
    if longest <= notice_ms then return end
    stalled = true
    io.warn('Session records have waited more than 60 seconds for the phone (' .. waiting .. ' waiting), because sync fails: '
      .. tostring(reason))
  end

  adapter.parent = parent_thread

  function adapter.open(thread)
    local found = {}
    for request, item in pairs(pending) do
      if item.thread == thread then found[#found + 1] = { request = request, order = item.order } end
    end
    if #found > open_limit then return nil end
    table.sort(found, function(a, b) return a.order < b.order end)
    local requests = {}
    for i, item in ipairs(found) do requests[i] = item.request end
    return requests
  end

  function adapter.prompts(buf)
    return prompted[buf] and prompted[buf].order or 0
  end

  function adapter.prompt_at(buf)
    return prompted[buf] and prompted[buf].at or nil
  end

  function adapter._state(buf)
    return { reported = reported[buf] ~= nil, parents = parents[buf] ~= nil, prompted = prompted[buf] ~= nil }
  end

  local function invalid_text(kind, buf)
    io.warn('A ' .. kind .. ' for ' .. io.title(buf) .. ' holds text that is not valid UTF-8, and the phone does not receive it.')
  end

  function adapter.message(buf, role, text)
    if not io.active() or not live(buf) or not roles[role] or type(text) ~= 'string' or text == '' then return end
    if not io.valid_utf8(text) then return invalid_text('session.message', buf) end
    if not publish(buf, 'session.message', { role = role, text = text }) then oversized('session.message') end
  end

  function adapter.emit(buf, kind, body)
    local record
    if buf == nil then
      record = enqueue(nil, kind, body)
      drain()
    else
      record = publish(buf, kind, body)
    end
    return record and record.id
  end

  function adapter.prompt(buf, spec, answer)
    if not io.active() or not live(buf) then return end
    local choices, free = spec.choices or {}, spec.free == true
    if not kinds[spec.kind] or type(spec.text) ~= 'string' or not spec.text:find('[^ \t\n\r]') or not strings(choices)
      or (#choices == 0 and not free) then
      return
    end
    for _, text in ipairs({ spec.text, unpack(choices) }) do
      if not io.valid_utf8(text) then return invalid_text('session.prompt', buf) end
    end
    local request, thread = io.id(), io.thread(buf)
    local body = { request = request, kind = spec.kind, text = spec.text, choices = choices, free = free }
    local record = add(buf, thread, 'session.prompt', body)
    if not record then return oversized('session.prompt') end
    opened = opened + 1
    prompted[buf] = { order = opened, at = math.max(record.at, prompted[buf] and prompted[buf].at or 0) }
    pending[request] = { buf = buf, thread = thread, answer = answer, choices = #choices, free = free, order = opened }
    io.refresh()
    drain()
    local closed = false
    return function(result)
      if closed then return end
      closed, pending[request] = true, nil
      if not io.active() then return end
      local text = type(result) == 'string' and io.valid_utf8(result) and result or 'Closed'
      if not enqueue(buf, 'session.closed', { request = request, text = text }, thread) then
        enqueue(buf, 'session.closed', { request = request, text = 'Closed' }, thread)
      end
      io.refresh()
      drain()
    end
  end

  function adapter.receive(buf, record)
    local body = record.body
    local request = pending[body.request]
    local function drop(reason) io.warn('Phone answer for ' .. io.title(buf) .. ' dropped: ' .. reason) end
    if not request then return drop('the request is unknown or already closed') end
    if request.buf ~= buf or request.thread ~= record.thread then return drop('the request belongs to another session') end
    if not io.active() then return drop('session sync is not active') end
    local index, text = body.index, body.text
    if vim.tbl_count(body) ~= 2 or (index == nil) == (text == nil) then return drop('the answer must hold either a choice or a text') end
    if index ~= nil then
      if type(index) ~= 'number' or index % 1 ~= 0 or index < 1 or index > request.choices then
        local noun = request.choices == 1 and ' choice' or ' choices'
        return drop('choice ' .. tostring(index) .. ' is out of range for ' .. request.choices .. noun)
      end
    elseif not request.free then
      return drop('the request takes no free text')
    elseif type(text) ~= 'string' or text == '' or #text > text_limit or text:find('%z') then
      return drop('the text must hold 1 to 8,192 bytes without NUL')
    end
    local accepted, result = pcall(request.answer, index, text)
    if accepted and result == true then
      pending[body.request] = nil
      return
    end
    drop(accepted and 'Neovim did not accept it' or 'error: ' .. tostring(result))
  end

  return adapter
end

return M
