local M = {}
local prefix = 'STRAPS-ANSWER/1 '

local function frames(event, id)
  local raw, parts = vim.json.encode(event), {}
  local start = 1
  while start <= #raw do
    local last = math.min(start + 7499, #raw)
    while true do
      while last < #raw and raw:byte(last + 1) >= 128 and raw:byte(last + 1) < 192 do last = last - 1 end
      local part = raw:sub(start, last)
      if #vim.json.encode(part) <= 8000 then
        parts[#parts + 1] = part
        break
      end
      last = math.floor((last + start) / 2)
    end
    start = last + 1
  end
  for i, part in ipairs(parts) do
    parts[i] = 'STRAPS/1 ' .. vim.json.encode({ id = id, part = i, total = #parts, data = part })
  end
  return parts
end

function M.new(io)
  local adapter = { active = io.active }
  local pending, registered, queue = {}, {}, {}
  local busy, retry, recovered = false, false, false
  local function drain()
    if busy or not io.active() then return end
    local item = queue[1]
    if not item and recovered and not retry then return end
    if item and not registered[item.thread] and vim.api.nvim_buf_is_loaded(item.buf) and vim.b[item.buf].straps_session then return end
    busy = true
    local function failed(reason)
      if not retry then io.warn('Session sync send failed. Retrying: ' .. reason) end
      retry = true
      vim.defer_fn(function() busy = false; drain() end, 5000)
    end
    local function advance()
      busy, retry = false, false
      item.next = item.next + 1
      if not item.parts[item.next] then table.remove(queue, 1) end
      drain()
    end
    local function send()
      local body = vim.json.encode({ from = item.title, thread_id = item.thread, text = item.parts[item.next] })
      io.run('send-mirror', body, function(output)
        local ok, receipt = pcall(vim.json.decode, output)
        if not ok or type(receipt) ~= 'table' then return failed('Invalid send receipt') end
        if receipt.status == 'queued' then
          item.saved = true
          return failed('Relay unavailable')
        end
        if receipt.status ~= 'sent' then return failed('Invalid send receipt') end
        advance()
      end, failed)
    end
    if retry or not recovered then
      io.run('retry-mirror', '', function(output)
        local ok, receipt = pcall(vim.json.decode, output)
        if not ok or type(receipt) ~= 'table' or receipt.status ~= 'sent' then return failed('Invalid retry receipt') end
        recovered = true
        if item and item.saved then item.saved = nil; return advance() end
        busy, retry = false, false
        drain()
      end, failed)
    else
      send()
    end
  end

  local reported = {}
  local function enqueue(buf, event, address)
    queue[#queue + 1] = { buf = buf, thread = address.thread, title = address.title, parts = frames(event, io.id()), next = 1 }
  end

  local function live(buf)
    return type(buf) == 'number' and buf > 0 and vim.api.nvim_buf_is_loaded(buf) and vim.b[buf].straps_session == true
  end

  local function reconcile(buf, seen, registering)
    if not live(buf) or seen[buf] then return end
    seen[buf] = true
    local parent, last = vim.b[buf].straps_parent, reported[buf]
    local id, title
    if live(parent) then
      reconcile(parent, seen, registering)
      id, title = io.thread(parent), io.title(parent)
    elseif last then
      id, title = last.parent, last.text
    else
      return
    end
    local thread = io.thread(buf)
    if thread == id or not io.valid_id(id) then return end
    local state = vim.b[buf].straps_status
    local status = state == 'running' and 'working' or state == 'idle' and 'idle' or 'unknown'
    local event = { kind = 'subagent', parent = id, text = title, status = status }
    if vim.deep_equal(last, event) then return end
    enqueue(buf, event, { thread = thread, title = io.title(buf) })
    reported[buf] = event
    if not registering and not registered[thread] then io.refresh() end
  end

  function adapter.register(bufs, synced)
    local seen = {}
    for _, buf in ipairs(bufs) do reconcile(buf, seen, not synced) end
    for buf in pairs(reported) do if not seen[buf] then reported[buf] = nil end end
  end

  function adapter.synced(sessions, bufs)
    registered = {}
    for _, session in ipairs(sessions) do registered[session.thread_id] = true end
    adapter.register(bufs, true)
    drain()
  end

  function adapter.changed(buf)
    if not live(buf) or not io.active() then return end
    reconcile(buf, {})
    drain()
  end

  local function publish(buf, event, address)
    if not address then
      reconcile(buf, {})
      address = { buf = buf, thread = io.thread(buf), title = io.title(buf) }
    end
    enqueue(buf, event, address)
    if not registered[address.thread] then io.refresh() end
    drain()
    return address
  end

  function adapter.message(buf, role, text)
    if io.active() and text ~= '' then publish(buf, { kind = role, text = text }) end
  end

  function adapter.prompt(buf, spec, answer)
    if not io.active() or not vim.b[buf].straps_session then return end
    local id = io.id()
    local address = publish(buf, { kind = spec.kind, request = id, text = spec.text, choices = spec.choices, free = spec.free == true })
    pending[id] = { buf = buf, thread = address.thread, answer = answer, choices = #(spec.choices or {}), free = spec.free == true }
    local closed = false
    return function(result)
      if closed then return end
      closed, pending[id] = true, nil
      if io.active() then publish(buf, { kind = 'closed', request = id, text = result or 'Closed' }, address) end
    end
  end

  function adapter.receive(buf, record)
    if not vim.startswith(record.text, prefix) then return false end
    local request = pending[record.reply_to]
    if not request or request.buf ~= buf or request.thread ~= record.thread_id or not io.active() then return true end
    local ok, data = pcall(vim.json.decode, record.text:sub(#prefix + 1))
    if not ok or type(data) ~= 'table' or vim.tbl_count(data) ~= 1 then return true end
    local index, text = data.index, data.text
    if type(index) == 'number' and index % 1 == 0 and index >= 1 and index <= request.choices
      or request.free and type(text) == 'string' and text ~= '' and not text:find('%z') then
      local accepted, result = pcall(request.answer, index, text)
      if accepted and result == true then pending[record.reply_to] = nil end
      if not accepted then io.warn('Could not apply phone answer: ' .. tostring(result)) end
    end
    return true
  end

  return adapter
end

return M
