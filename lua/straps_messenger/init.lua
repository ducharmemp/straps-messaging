local M = {}
local config
local mirror
local live
local limit = 1024 * 1024
local text_limit = 65536
local received_text_limit = 8192
local helper_timeout = 65000
local fast_limit = 3
local error_limit = 3
local body_prefix = '│ '
local body_namespace = vim.api.nvim_create_namespace('straps_messenger.body')
local draft_buffers = {}
local newest_seen
local watch = { generation = 0, status = 'off', fast_empties = 0, errors = { wait = 0, sync = 0 }, sync = false }
local unsupported_message = 'Watch stopped (relay or helper does not support waiting)'
local retrying_message = 'Watch retrying after errors'
local inbound = { state = 'inactive', too_old = false }
local inbound_group = vim.api.nvim_create_augroup('straps_messenger.inbound', { clear = false })
local syncing = { running = 0, after = {}, live = {} }
local more_limit = 16
local session_limit = 64
local title_limit = 256
local section_limit = 2048
local section_names = 13
local depth_limit = 32
local sync_exit_ms = 1000
local leave_ms = 3000
local reservation_limit = 1048576
local sections = {}
local blocked = {}
local stamps = {}
local refresh_scheduled = false
local refreshed
M._timing = { retry_ms = 1000, backoff_ms = 30000, fast_ms = 1000, unpaired_ms = 60000, poll_ms = 60000, refresh_ms = 1000 }

local function announce(message, level)
  vim.notify('straps-messenger: ' .. message, level, { title = 'Messenger' })
end

local function notify(message) announce(message, vim.log.levels.ERROR) end

local function warn(message) announce(message, vim.log.levels.WARN) end

local function inform(message) announce(message, vim.log.levels.INFO) end

local function counted(count, noun)
  return count .. ' ' .. noun .. (tostring(count) == '1' and '' or 's')
end

local function valid_text(text)
  return type(text) == 'string' and #text > 0 and #text <= text_limit and not text:find('\0', 1, true)
end

local function state_exists(settings)
  return vim.uv.fs_stat(settings.state .. '/state.json') ~= nil
end

local function scratch(title, lines, editable)
  local buf = vim.api.nvim_create_buf(false, true)
  vim.api.nvim_buf_set_name(buf, 'messenger://' .. title .. '/' .. buf)
  vim.bo[buf].buftype = 'nofile'
  vim.bo[buf].bufhidden = 'wipe'
  vim.bo[buf].swapfile = false
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, lines)
  vim.bo[buf].modifiable = editable
  vim.cmd('botright split')
  vim.api.nvim_win_set_buf(0, buf)
  return buf
end

local function run(command, input, done, settings, offset, on_timeout, on_error)
  on_error = on_error or notify
  settings = settings or config
  if not settings then return notify("Call require('straps_messenger').setup() first") end
  local chunks, bytes, failed = {}, 0, false
  local process
  local function output(err, data)
    if err then failed = true end
    if not data then return end
    bytes = bytes + #data
    if bytes > limit then
      failed = true
      if process then process:kill(9) end
      return
    end
    if not failed then chunks[#chunks + 1] = data end
  end
  local errors, error_bytes = {}, 0
  local function stderr(err, data)
    if err then failed = true end
    if not data then return end
    error_bytes = error_bytes + #data
    if error_bytes > limit then
      failed = true
      if process then process:kill(9) end
    else
      errors[#errors + 1] = data
    end
  end
  local argv = { settings.helper, '--state', settings.state, command }
  if offset then argv[#argv + 1] = offset end
  local ok, result = pcall(vim.system, argv, {
    stdin = input,
    timeout = helper_timeout,
    text = true,
    stdout = output,
    stderr = stderr,
  }, function(result)
    vim.schedule(function()
      if result.code == 124 and on_timeout then return on_timeout() end
      if failed then return on_error('Helper output exceeded limit or stream failed') end
      if result.code ~= 0 then return on_error('Helper failed (' .. result.code .. '): ' .. table.concat(errors), result.code) end
      if result.signal ~= 0 then return on_error('Helper stopped by signal ' .. result.signal) end
      done(table.concat(chunks))
    end)
  end)
  if not ok then
    local reason = tostring(result):gsub('^vim/_core/system:%d+: ', ''):gsub('^[^\n:]-vim/_system%.lua:%d+: ', '')
    on_error('Cannot start helper: ' .. reason)
    return
  end
  process = result
  return process
end

local function draft(text, reply_to)
  if not valid_text(text) then return notify('Draft must contain 1–65536 bytes without NUL') end
  if reply_to ~= nil and (type(reply_to) ~= 'string' or reply_to == '' or #reply_to > 1024) then
    return notify('Invalid reply id')
  end
  local buf = scratch('draft', vim.split(text, '\n', { plain = true }), true)
  draft_buffers[buf] = reply_to or false
  vim.api.nvim_create_autocmd('BufWipeout', { buffer = buf, once = true, callback = function() draft_buffers[buf] = nil end })
end

local function send_text(text, reply_to)
  if not valid_text(text) then return notify('Message must contain 1–65536 bytes without NUL') end
  scratch('send-review', vim.split(text, '\n', { plain = true }), false)
  local records = { { type = 'note', body = { text = text, reply = reply_to } } }
  local settings = config
  vim.ui.select({ 'Cancel', 'Send' }, { prompt = 'Send this full message?\n' .. text }, function(choice)
    if choice ~= 'Send' then return end
    run('send', vim.json.encode(records), function(output)
      local ok, receipt = pcall(vim.json.decode, output)
      local status = ok and type(receipt) == 'table' and receipt.status
      if status == 'sent' then return inform('Message sent') end
      if status ~= 'queued' then return notify('Invalid send receipt') end
      warn('Message queued, because the relay did not accept it (' .. tostring(receipt.error)
        .. '). :MessengerRetry submits it now. Otherwise the helper submits it with the next send or sync after the queue backoff,'
        .. ' which lasts 5 seconds after each failed submission. A sync runs only when inbound_sessions is on.')
    end, settings)
  end)
end

local function valid_id(id)
  return type(id) == 'string' and #id == 32 and id:match('^[0-9a-f]+$') ~= nil
end

local function valid_type(value)
  return type(value) == 'string' and #value <= 64 and value:match('^[a-z0-9._-]+$') ~= nil
end

local function valid_record(record)
  return type(record) == 'table' and valid_id(record.id) and valid_type(record.type) and type(record.body) == 'table'
    and (record.thread == nil or valid_id(record.thread))
end

local function valid_text_body(body)
  return type(body.text) == 'string' and #body.text <= received_text_limit and (body.reply == nil or valid_id(body.reply))
end

local shown_types = { ['note.reply'] = true, ['session.send'] = true }

local function now_ms()
  local seconds, microseconds = vim.uv.gettimeofday()
  return seconds * 1000 + math.floor(microseconds / 1000)
end

local function newest_id(page)
  local head = page[1]
  if type(head) == 'table' and type(head.id) == 'string' then return head.id end
end

local function wait_status(output)
  local ok, result = pcall(vim.json.decode, output or '')
  return ok and type(result) == 'table' and result.status or nil
end

local function elapsed_ms(start)
  return (vim.uv.hrtime() - start) / 1e6
end

local function fast(elapsed)
  return elapsed < M._timing.fast_ms
end

local function receive(command, offset, settings)
  settings = settings or config
  local function recover()
    notify('Receive timed out. Opening messages saved before the timeout (:MessengerInbox).')
    receive('inbox', nil, settings)
  end
  run(command, '', function(output)
    local ok, records = pcall(vim.json.decode, output)
    if not ok or not vim.islist(records) then return notify('Invalid helper message array') end
    if settings == config and (offset == nil or tonumber(offset) == 0) then
      newest_seen = newest_id(records)
    end
    local lines, body_rows = {}, {}
    local invalid = false
    for _, record in ipairs(records) do
      if not valid_record(record) or (shown_types[record.type] and not valid_text_body(record.body)) then
        invalid = true
      elseif shown_types[record.type] then
        if #lines > 0 then lines[#lines + 1] = '' end
        lines[#lines + 1] = vim.json.encode({ id = record.id, type = record.type, thread = record.thread, reply = record.body.reply })
        lines[#lines + 1] = ''
        for _, line in ipairs(vim.split(record.body.text, '\n', { plain = true })) do
          body_rows[#body_rows + 1] = #lines
          lines[#lines + 1] = line
        end
      end
    end
    if not invalid or #lines > 0 then
      local buf = scratch(command, lines, false)
      vim.wo.wrap = true
      vim.wo.showbreak = body_prefix
      for _, row in ipairs(body_rows) do
        vim.api.nvim_buf_set_extmark(buf, body_namespace, row, 0, {
          virt_text = { { body_prefix, 'Comment' } }, virt_text_pos = 'inline',
        })
      end
    end
    if invalid then notify('Skipped invalid helper messages') end
  end, settings, offset, command == 'receive' and recover or nil)
end

local utf_range = vim.lpeg.utfR
local utf8_pattern = (utf_range(0, 0xd7ff) + utf_range(0xe000, 0x10ffff)) ^ 0 * -1

local function valid_utf8(text)
  return utf8_pattern:match(text) ~= nil
end

local title_pattern = (utf_range(0x20, 0x7e) + utf_range(0x80, 0xd7ff) + utf_range(0xe000, 0x10ffff)) ^ 1 * -1

local function usable_title(title)
  return type(title) == 'string' and #title <= 8192 and title_pattern:match(title) ~= nil
end

local function sender_title(buf)
  if type(buf) ~= 'number' or buf <= 0 or not vim.api.nvim_buf_is_valid(buf) then return 'Untitled task' end
  local path = vim.api.nvim_buf_get_name(buf)
  if path ~= '' and vim.bo[buf].buftype == '' then
    local title = require('straps.state').session_title(path)
    if usable_title(title) then return title end
    if usable_title(vim.fs.basename(path)) then return vim.fs.basename(path) end
  elseif usable_title(path) then
    return path
  end
  return 'Untitled task'
end

local function random_id()
  local bytes = assert(vim.uv.random(16))
  return (bytes:gsub('.', function(byte) return ('%02x'):format(byte:byte()) end))
end

local function path_thread(buf)
  local path = vim.api.nvim_buf_get_name(buf)
  local real = vim.bo[buf].buftype == '' and path ~= '' and vim.uv.fs_realpath(path)
  if not real then return nil end
  local id = vim.fn.sha256('straps-messenger thread\0' .. real):sub(1, 32)
  for _, other in ipairs(vim.api.nvim_list_bufs()) do
    if other ~= buf and vim.b[other].straps_session and vim.b[other].straps_messenger_thread_id == id then return nil end
  end
  return id
end

local function thread_id(buf)
  assert(type(buf) == 'number' and buf > 0 and vim.api.nvim_buf_is_loaded(buf), 'Expected a live Straps buffer')
  local id = vim.b[buf].straps_messenger_thread_id
  if not id then
    id = config.session_sync and random_id() or path_thread(buf) or random_id()
    vim.b[buf].straps_messenger_thread_id = id
  end
  return id
end

local function new_count(page)
  local count = 0
  for _, message in ipairs(page) do
    if newest_seen and type(message) == 'table' and message.id == newest_seen then
      return count > 0 and tostring(count) or nil
    end
    if type(message) ~= 'table' or message.type == 'note.reply' then count = count + 1 end
  end
  if count == 0 then return nil end
  return #page >= 16 and count .. '+' or tostring(count)
end

local function cancel_poll()
  local poll = watch.poll
  watch.poll = nil
  if poll then
    poll.timer:stop()
    poll.timer:close()
  end
  return poll
end

local function stop_watch()
  watch.generation = watch.generation + 1
  cancel_poll()
  if watch.process and (watch.command == 'wait' or watch.command == 'inbox') then pcall(watch.process.kill, watch.process, 9) end
  watch.process, watch.command, watch.fast_empties, watch.errors, watch.sync = nil, nil, 0, { wait = 0, sync = 0 }, false
  watch.status = 'off'
end

local function instance()
  local id = vim.g.straps_messenger_instance
  if not valid_id(id) then
    id = random_id()
    vim.g.straps_messenger_instance = id
  end
  return id
end

local function utf8_cut(text, size)
  if #text <= size then return text end
  local cut = size
  while cut > 0 and text:byte(cut + 1) >= 0x80 and text:byte(cut + 1) < 0xc0 do cut = cut - 1 end
  return text:sub(1, cut)
end

local function top_sessions()
  local found = {}
  for _, buf in ipairs(vim.api.nvim_list_bufs()) do
    if vim.api.nvim_buf_is_loaded(buf) and vim.b[buf].straps_session == true and (config.session_sync or vim.b[buf].straps_parent == nil) then
      local path = vim.api.nvim_buf_get_name(buf)
      if config.session_sync or vim.bo[buf].buftype ~= '' or (path ~= '' and vim.uv.fs_realpath(path)) then found[#found + 1] = buf end
    end
  end
  table.sort(found, function(a, b)
    local fa, fb = vim.b[a].straps_last_focus or 0, vim.b[b].straps_last_focus or 0
    if fa ~= fb then return fa > fb end
    return a > b
  end)
  return found
end

local function process_thread(buf)
  local seen = {}
  while vim.api.nvim_buf_is_valid(buf) and not config.session_sync and vim.b[buf].straps_parent ~= nil and not seen[buf] do
    seen[buf] = true
    buf = vim.b[buf].straps_parent
  end
  if vim.api.nvim_buf_is_loaded(buf) and vim.b[buf].straps_session == true then return thread_id(buf) end
end

local function stop_live()
  if live then live.stop() end
  live = nil
end

local function session_of(thread)
  for _, buf in ipairs(top_sessions()) do
    if vim.b[buf].straps_messenger_thread_id == thread then return buf end
  end
end

local function titles(bufs)
  local names = {}
  for _, buf in ipairs(bufs) do names[#names + 1] = sender_title(buf) end
  return table.concat(names, ', ')
end

local function report_change(key, bufs, message)
  local value = {}
  for _, buf in ipairs(bufs) do value[#value + 1] = tostring(buf) end
  value = table.concat(value, ',')
  if inbound[key] == value then return end
  inbound[key] = value
  if #bufs > 0 then warn(message .. titles(bufs)) end
end

local function session_title(buf)
  return utf8_cut(sender_title(buf), title_limit)
end

local function session_status(buf)
  if blocked[buf] then return 'blocked' end
  local status = vim.b[buf].straps_status
  return status == 'running' and 'working' or status == 'idle' and 'idle' or 'unknown'
end

local function stamped(item, prompts, prompt_at)
  local content = vim.json.encode({ item.title, item.parent or false, item.status, item.open or false, prompts })
  local stamp = stamps[item.thread]
  if not stamp or stamp.content ~= content then stamp = { content = content, as_of = math.max(now_ms(), (prompt_at or -1) + 1) } end
  item.as_of = stamp.as_of
  return stamp
end

local function listed_sessions()
  local seen, list, duplicates, excluded, kept = {}, {}, {}, {}, {}
  local bufs = top_sessions()
  if mirror then mirror.register(bufs) end
  for _, buf in ipairs(bufs) do
    local id = thread_id(buf)
    if seen[id] then
      duplicates[#duplicates + 1] = buf
    elseif config.session_sync or #list < session_limit then
      seen[id] = true
      local item = {
        thread = id, title = session_title(buf), status = session_status(buf),
        parent = mirror and mirror.parent(buf) or nil, open = mirror and mirror.open(id) or nil,
      }
      kept[id] = stamped(item, mirror and mirror.prompts(buf) or 0, mirror and mirror.prompt_at(buf) or nil)
      list[#list + 1] = item
    else
      seen[id] = true
      excluded[#excluded + 1] = buf
    end
  end
  report_change('duplicates', duplicates, 'Sessions left off the phone because another session holds their thread: ')
  report_change('excluded', excluded, 'Sessions left off the phone because 64 more recently focused sessions are listed: ')
  stamps = kept
  return list
end

local function sync_input(settings, leave)
  local body = { instance = instance(), pid = vim.fn.getpid(), sessions = {}, waiting = {} }
  if leave then
    body.leave = true
    return vim.json.encode(body)
  end
  if settings.session_sync then body.mirror = true end
  local cwd = vim.fn.getcwd(-1, -1)
  if valid_utf8(cwd) then body.cwd = cwd end
  if next(sections) ~= nil then body.sections = sections end
  body.sessions = listed_sessions()
  return vim.json.encode(body)
end

local function sync_result(output)
  local ok, result = pcall(vim.json.decode, output or '')
  if not ok or type(result) ~= 'table' or result.status ~= 'ok' or type(result.slots) ~= 'string' then return nil end
  for _, field in ipairs({ 'cut', 'deliver', 'undeliverable', 'section_errors' }) do
    if result[field] == nil then result[field] = {} end
    if type(result[field]) ~= 'table' or not vim.islist(result[field]) then return nil end
  end
  return result
end

local reasons = {
  clock = 'message more than 24 hours old, or phone clock off',
  cut = 'session cut by the 64-session cap',
  fault = 'context transaction fault',
  context = 'a context operation is active',
  image = 'an image waits for approval',
  unlisted = 'session not open',
}

local function reason_text(reason)
  return reasons[reason] or tostring(reason)
end

local function phone_name(thread, buf)
  buf = buf or (valid_id(thread) and session_of(thread))
  if buf then return sender_title(buf) end
  return type(thread) == 'string' and thread or 'an unknown session'
end

local function undelivered(thread, buf, reason, answer)
  if answer then return warn('Phone answer for ' .. phone_name(thread, buf) .. ' dropped (' .. reason_text(reason) .. ').') end
  warn('Phone message for ' .. phone_name(thread, buf) .. ' not delivered (' .. reason_text(reason)
    .. '). It stays in :MessengerInbox.')
end

local function deliver_send(buf, record)
  local ok, err = pcall(require('straps.steering').deliver, buf, record.body.text, function(result, reason)
    if result == 'refused' then
      undelivered(record.thread, buf, reason)
    elseif result == 'dropped' then
      undelivered(record.thread, buf, 'session stopped before the message could steer it')
    elseif result == 'appended' then
      warn('Phone message for ' .. sender_title(buf) .. ' is in the transcript, and no run started'
        .. (reason and (' (' .. reason .. ')') or '') .. '. It goes with the next send.')
    end
  end)
  if not ok then undelivered(record.thread, buf, 'error: ' .. tostring(err)) end
end

local function deliver_record(record)
  if not valid_record(record) or not record.thread then return false end
  local answer = record.type == 'session.answer'
  if not answer and not (record.type == 'session.send' and valid_text_body(record.body)) then return false end
  if answer and not mirror then return true end
  local buf = session_of(record.thread)
  if not buf then
    undelivered(record.thread, nil, 'unlisted', answer)
  elseif answer then
    mirror.receive(buf, record)
  else
    deliver_send(buf, record)
  end
  return true
end

local function deliver_records(records)
  local invalid = false
  for _, record in ipairs(records) do
    if not deliver_record(record) then invalid = true end
  end
  if invalid then notify('Skipped invalid helper messages') end
end

local function handed_out(output)
  local ok, result = pcall(vim.json.decode, output or '')
  if ok and type(result) == 'table' and type(result.deliver) == 'table' and vim.islist(result.deliver) then
    return result.deliver
  end
  return {}
end

local function check_stranded()
  local steering = require('straps.steering')
  for _, buf in ipairs(top_sessions()) do
    if not vim.b[buf].straps_messenger_stranded and steering.stranded_phone(buf) then
      vim.b[buf].straps_messenger_stranded = true
      undelivered(nil, buf, 'fault')
    end
  end
end

local refresh

local function report_sections(errors, checked)
  local known, current, names = inbound.section_errors or {}, {}, {}
  if checked == false then current = vim.deepcopy(known) end
  for _, item in ipairs(errors) do
    if type(item) == 'table' then
      local name = tostring(item.name)
      if current[name] == nil then names[#names + 1] = name end
      current[name] = tostring(item.error)
    end
  end
  table.sort(names)
  for _, name in ipairs(names) do
    if known[name] ~= current[name] then warn('Section ' .. name .. ' not published: ' .. current[name]) end
  end
  inbound.section_errors = current
end

local function report_reservations(left)
  local low = type(left) == 'number' and left < reservation_limit / 10
  if low and not inbound.reservations_low then
    warn(counted(left, 'send reservation') .. ' of 1,048,576 left for this pair. Each sent chunk and each change of the session'
      .. ' list uses one. Pair again before they run out.')
  end
  inbound.reservations_low = low
end

local schedule_refresh

local function sync_after(ms)
  if inbound.held then return end
  local owner = inbound
  owner.held = true
  vim.defer_fn(function()
    owner.held = nil
    if owner == inbound then schedule_refresh() end
  end, math.ceil(ms))
end

local function handle_sync(result)
  if result.slots == 'failed' or result.slots == 'retrying' then
    inbound.slot = 'retrying'
    if type(result.slots_error) == 'string' and result.slots_error ~= inbound.slot_error then
      inbound.slot_error = result.slots_error
      notify('Session state not published; retrying: ' .. result.slots_error)
    end
  elseif result.slots == 'unsupported' then
    if inbound.slot ~= 'unsupported' then
      notify('The relay does not support slots, so the phone lists no sessions. Upgrade the relay.')
    end
    inbound.slot, inbound.slot_error = 'unsupported', nil
  else
    inbound.slot, inbound.slot_error = nil, nil
  end
  inbound.pending = type(result.pending) == 'number' and result.pending or 0
  if type(result.dropped) == 'number' and result.dropped > 0 then
    warn(counted(result.dropped, 'phone envelope') .. ' dropped, because the helper could not decrypt or parse '
      .. (result.dropped == 1 and 'it' or 'them') .. '. An envelope from before the protocol upgrade causes this once.')
  end
  report_sections(result.section_errors, result.sections_checked)
  report_reservations(result.reservations_left)
  if type(result.held_ms) == 'number' and result.held_ms > 0 then sync_after(result.held_ms) end
  local cut = {}
  for _, thread in ipairs(result.cut) do cut[#cut + 1] = tostring(thread) end
  table.sort(cut)
  local key = table.concat(cut, ',')
  if inbound.cut ~= key then
    inbound.cut = key
    if #cut > 0 and not config.session_sync then
      local names = {}
      for _, thread in ipairs(cut) do names[#names + 1] = phone_name(thread) end
      warn('Sessions left off the phone because other Neovims hold the first 64: ' .. table.concat(names, ', '))
    end
  end
  if type(result.stale_seq) == 'number' and result.stale_seq > 0 then
    warn(counted(result.stale_seq, 'phone envelope') .. ' dropped as repeats. Either the pairing was imported again after'
      .. ' the app lost its state (pair again), or the relay served old records (for example from a restored backup).')
  end
  if type(result.pruned_new) == 'number' and result.pruned_new > 0 then
    warn(counted(result.pruned_new, 'unread phone message') .. ' pruned from the full inbox.')
  end
  for _, item in ipairs(result.undeliverable) do
    local record = type(item) == 'table' and type(item.record) == 'table' and item.record or {}
    undelivered(record.thread, nil, type(item) == 'table' and item.reason or nil, record.type == 'session.answer')
  end
  if result.live_ms ~= nil then
    live = live or require('straps_messenger.live').new(config, instance(), process_thread, warn)
    live.synced(result.live_ms)
  end
end

local function begin_sync()
  syncing.running = syncing.running + 1
  local entry = {}
  syncing.live[entry] = true
  return entry
end

local function end_sync(entry)
  syncing.live[entry] = nil
  syncing.running = syncing.running - 1
  if syncing.running > 0 then return end
  local after = syncing.after
  syncing.after = {}
  for _, queued in ipairs(after) do queued.go() end
end

local function leave(settings)
  local function go()
    run('sync', sync_input(settings, true), function() end, settings, nil, nil, function() end)
  end
  if syncing.running > 0 then syncing.after[#syncing.after + 1] = { settings = settings, go = go } else go() end
end

local function cancel_leaves(settings)
  syncing.after = vim.tbl_filter(function(queued)
    return queued.settings.helper ~= settings.helper or queued.settings.state ~= settings.state
  end, syncing.after)
end

local function stop_syncs()
  for _, entry in ipairs(vim.tbl_keys(syncing.live)) do
    if entry.process then pcall(entry.process.wait, entry.process, sync_exit_ms) end
  end
end

local function leave_now(settings)
  stop_syncs()
  pcall(function()
    vim.system({ settings.helper, '--state', settings.state, 'sync' }, { stdin = sync_input(settings, true), text = true })
      :wait(leave_ms)
  end)
end

refresh = function()
  if inbound.state ~= 'active' then return end
  local poll = cancel_poll()
  if poll then return poll.sync() end
  if watch.refresh then return end
  watch.refresh = true
  if watch.command == 'wait' and watch.process then pcall(watch.process.kill, watch.process, 9) end
end

schedule_refresh = function()
  if refresh_scheduled then return end
  refresh_scheduled = true
  local function go()
    refresh_scheduled = false
    refreshed = vim.uv.hrtime()
    refresh()
  end
  local wait = refreshed and math.ceil(M._timing.refresh_ms - elapsed_ms(refreshed)) or 0
  if wait > 0 then vim.defer_fn(go, wait) else vim.schedule(go) end
end

local activate
local function stop_timer()
  if inbound.timer then
    inbound.timer:stop()
    inbound.timer:close()
    inbound.timer = nil
  end
end

local function start_timer()
  if inbound.timer then return end
  inbound.timer = vim.uv.new_timer()
  inbound.timer:start(M._timing.unpaired_ms, M._timing.unpaired_ms, vim.schedule_wrap(function() activate() end))
end

local function drop_leave_autocmd()
  if inbound.leave_autocmd then pcall(vim.api.nvim_del_autocmd, inbound.leave_autocmd) end
  inbound.leave_autocmd = nil
end

local function deactivate()
  stop_watch()
  stop_live()
  inbound.state = 'inactive'
  drop_leave_autocmd()
  start_timer()
end

local function start_watch(settings)
  local generation = watch.generation
  local polling = false
  watch.status = 'running'
  local function current() return watch.generation == generation end
  local function later(ms, step)
    vim.defer_fn(function() if current() then step() end end, ms)
  end
  local function launch(command, done, on_error, input, always)
    watch.command = command
    watch.process = run(command, input or '', function(value)
      if always then always(value) end
      if current() then done(value) end
    end, settings, nil, nil, function(reason)
      if always then always(nil) end
      if current() then on_error(reason) end
    end)
    return watch.process
  end
  local then_sync
  local function healthy(kind)
    watch.errors[kind] = 0
    if watch.status == 'retrying' and watch.errors.wait < error_limit and watch.errors.sync < error_limit then
      watch.status = polling and 'unsupported' or 'running'
    end
  end
  local function failure(kind, reason, retry)
    if watch.sync and not state_exists(settings) then return deactivate() end
    watch.fast_empties = 0
    watch.errors[kind] = watch.errors[kind] + 1
    local step = retry
    if kind == 'wait' then step = function() then_sync(retry) end end
    if watch.errors[kind] < error_limit then return later(M._timing.retry_ms, step) end
    if watch.errors[kind] == error_limit then
      watch.status = 'retrying'
      notify(retrying_message .. ': ' .. reason)
    end
    later(M._timing.backoff_ms, step)
  end
  local step_wait
  local step_receive
  local poll_due
  local function poll()
    poll_due = poll_due or vim.uv.now() + M._timing.poll_ms
    local entry = { timer = vim.uv.new_timer(), sync = function() then_sync(step_wait) end }
    watch.poll = entry
    entry.timer:start(math.max(poll_due - vim.uv.now(), 0), 0, vim.schedule_wrap(function()
      if watch.poll ~= entry then return end
      cancel_poll()
      poll_due = nil
      step_receive()
    end))
  end
  local function unsupported(message)
    watch.status = 'unsupported'
    notify(message)
    if watch.sync then
      polling = true
      poll()
    end
  end
  local function page(output)
    local ok, messages = pcall(vim.json.decode, output)
    if ok and vim.islist(messages) then return messages end
  end
  local function too_old(next)
    inbound.too_old, inbound.state = true, 'inactive'
    stop_live()
    drop_leave_autocmd()
    watch.sync = false
    notify('Phone sessions need a straps-message-client with the sync command, built from the same'
      .. ' straps-messaging revision as this extension; ' .. settings.helper .. ' is older.')
    if settings.watch then return next() end
    stop_watch()
  end
  local function step_sync(next, depth)
    depth = depth or 1
    local result
    local function failed(reason)
      if mirror then mirror.sync_failed(reason) end
      failure('sync', reason, next)
    end
    local built, body = pcall(sync_input, settings)
    if not built then return failed('Cannot build the session list: ' .. tostring(body)) end
    local entry = begin_sync()
    entry.process = launch('sync', function()
      if not result then return failed('Invalid sync result') end
      healthy('sync')
      local handled, err = pcall(function()
        if mirror then mirror.synced(vim.json.decode(body).sessions) end
        handle_sync(result)
        check_stranded()
      end)
      if not handled then notify('Session sync handling failed: ' .. tostring(err)) end
      if result.more == true and depth < more_limit then return step_sync(next, depth + 1) end
      next()
    end, function(reason)
      if reason:find('unknown command', 1, true) then return too_old(next) end
      failed(reason)
    end, body, function(output)
      end_sync(entry)
      result = output and sync_result(output)
      local delivered, err = pcall(deliver_records, output and handed_out(output) or {})
      if not delivered then notify('Phone message delivery failed: ' .. tostring(err)) end
    end)
  end
  then_sync = function(next)
    if watch.sync then return step_sync(next) end
    next()
  end
  step_receive = function()
    launch('receive', function(output)
      local messages = page(output)
      if not messages then return failure('wait', 'Invalid helper message array', step_receive) end
      local count = new_count(messages)
      newest_seen = newest_id(messages)
      healthy('wait')
      if count and settings.watch then
        inform(counted(count, 'new message') .. '. Run :MessengerInbox')
      end
      if not count and not polling then
        return then_sync(function() later(M._timing.retry_ms, step_wait) end)
      end
      then_sync(step_wait)
    end, function(reason) failure('wait', reason, step_receive) end)
  end
  step_wait = function()
    if watch.refresh then
      watch.refresh = nil
      return then_sync(step_wait)
    end
    if polling then return poll() end
    local start = vim.uv.hrtime()
    launch('wait', function(output)
      local elapsed = elapsed_ms(start)
      local status = wait_status(output)
      if status == 'ready' then
        watch.fast_empties = 0
        return step_receive()
      end
      if status ~= 'empty' then return failure('wait', 'Invalid wait result', step_wait) end
      if not fast(elapsed) then
        watch.fast_empties = 0
        healthy('wait')
        return then_sync(step_wait)
      end
      watch.fast_empties = watch.fast_empties + 1
      if watch.fast_empties >= fast_limit then return unsupported(unsupported_message) end
      then_sync(function() later(M._timing.retry_ms, step_wait) end)
    end, function(reason)
      if watch.refresh then return step_wait() end
      if reason:find('unknown command', 1, true) then
        return unsupported('Watch stopped (helper ' .. settings.helper .. ' does not support waiting)')
      end
      failure('wait', reason, step_wait)
    end)
  end
  local function step_inbox()
    launch('inbox', function(output)
      local messages = page(output)
      if not messages then return failure('wait', 'Invalid helper message array', step_inbox) end
      newest_seen = newest_id(messages)
      healthy('wait')
      then_sync(step_wait)
    end, function(reason) failure('wait', reason, step_inbox) end)
  end
  step_inbox()
end

activate = function()
  local settings = config
  if not settings or not settings.inbound_sessions or inbound.state == 'active' or inbound.too_old then return end
  if not state_exists(settings) then return start_timer() end
  inbound.state = 'active'
  cancel_leaves(settings)
  stop_timer()
  inbound.leave_autocmd = vim.api.nvim_create_autocmd('VimLeavePre', {
    group = inbound_group, callback = function()
      stop_live()
      leave_now(settings)
    end,
  })
  stop_watch()
  watch.sync = true
  start_watch(settings)
end

function M.status()
  if not config or not config.inbound_sessions then return 'off' end
  if inbound.too_old then return 'helper_too_old' end
  if inbound.state ~= 'active' then return 'unpaired' end
  if inbound.slot == 'unsupported' then return 'relay_unsupported' end
  if watch.status == 'unsupported' then return 'watch_unsupported' end
  if inbound.slot == 'retrying' or watch.status == 'retrying' then return 'retrying' end
  return 'running'
end

local function shape_error(value, depth)
  if depth > depth_limit then return 'nests deeper than 32 levels' end
  local named, other = false, false
  for key, member in pairs(value) do
    if type(key) == 'string' then named = true else other = true end
    if type(member) == 'table' then
      local reason = shape_error(member, depth + 1)
      if reason then return reason end
    end
  end
  if named and other then return 'holds a table that mixes list and string keys' end
  if other and not vim.islist(value) then return 'holds a list with holes' end
end

local function json_object(value)
  if type(value) ~= 'table' then return nil, 'must be a table that encodes as a JSON object' end
  for key in pairs(value) do
    if type(key) ~= 'string' then return nil, 'must be a table that encodes as a JSON object' end
  end
  local reason = shape_error(value, 1)
  if reason then return nil, reason end
  local object = next(value) == nil and vim.empty_dict() or vim.deepcopy(value)
  local ok, encoded = pcall(vim.json.encode, object)
  if not ok then return nil, 'cannot be encoded as JSON: ' .. tostring(encoded) end
  return object, encoded
end

local type_rule = 'must hold 1 to 64 characters from a-z, 0-9, ".", "_" and "-"'

function M.emit(buf, record_type, body)
  if not (config and config.session_sync and mirror and mirror.active()) then return nil, 'session_sync is not active' end
  if not valid_type(record_type) then return nil, 'type ' .. type_rule end
  if vim.startswith(record_type, 'session.') or record_type == 'note' or vim.startswith(record_type, 'note.') then
    return nil, 'the session and note types belong to straps-messenger'
  end
  if record_type == 'machine.watch' then return nil, 'only the phone sends machine.watch' end
  local object, reason = json_object(body)
  if not object then return nil, 'body ' .. reason end
  if not valid_utf8(reason) then return nil, 'body holds text that is not valid UTF-8' end
  if buf ~= nil and not (type(buf) == 'number' and buf > 0 and vim.api.nvim_buf_is_loaded(buf) and vim.b[buf].straps_session == true) then
    return nil, 'buf must be nil or a loaded Straps session buffer'
  end
  local id = mirror.emit(buf, record_type, object)
  if not id then return nil, 'record exceeds 524,288 encoded bytes' end
  return id
end

function M.section(name, body)
  if not (config and config.inbound_sessions) then return nil, 'inbound_sessions is off' end
  if not valid_type(name) then return nil, 'name ' .. type_rule end
  if name == 'sessions' or name == 'machine' or name == 'stats' then
    return nil, 'the sessions, machine and stats sections belong to straps-messenger'
  end
  local object, encoded
  if body ~= nil then
    object, encoded = json_object(body)
    if not object then return nil, 'body ' .. encoded end
    if #encoded > section_limit then return nil, 'body exceeds 2,048 encoded bytes' end
    if not valid_utf8(encoded) then return nil, 'body holds text that is not valid UTF-8' end
    if sections[name] == nil and vim.tbl_count(sections) >= section_names then
      return nil, 'this Neovim holds 13 sections already; the helper has 16 slots and uses three for sessions, machine and stats'
    end
  end
  sections[name] = object
  schedule_refresh()
  return true
end

local watch_reports = {
  running = 'Watch running',
  retrying = retrying_message,
  unsupported = unsupported_message,
  off = 'Watch off',
}

M.defaults = { helper = 'straps-message-client', state = vim.fn.stdpath('state') .. '/straps-messenger' }

local function absolute(value)
  return type(value) == 'string' and value:sub(1, 1) == '/' and not value:find('\0', 1, true)
end

function M.setup(opts)
  opts = vim.tbl_extend('force', M.defaults, opts or {})
  assert(absolute(opts.helper) or type(opts.helper) == 'string' and opts.helper ~= '' and not opts.helper:find('[/%z]'),
    'helper must be an absolute path or a command name on PATH')
  assert(absolute(opts.state), 'state must be an absolute path')
  assert(opts.watch == nil or type(opts.watch) == 'boolean', 'watch must be boolean')
  assert(opts.session_sync == nil or type(opts.session_sync) == 'boolean', 'session_sync must be boolean')
  if opts.session_sync then
    require('straps.relay')
    opts.inbound_sessions = true
  end
  assert(opts.inbound_sessions == nil or type(opts.inbound_sessions) == 'boolean', 'inbound_sessions must be boolean')
  if opts.inbound_sessions then
    local steering_ok, steering = pcall(require, 'straps.steering')
    local loop_ok, loop = pcall(require, 'straps.loop')
    assert(steering_ok and loop_ok and type(steering.deliver) == 'function' and type(steering.stranded_phone) == 'function'
      and type(loop.can_start) == 'function',
      'inbound_sessions requires a Straps revision with steering.deliver, steering.stranded_phone and loop.can_start')
  end
  vim.fn.mkdir(vim.fn.fnamemodify(opts.state, ':h'), 'p')
  local previous, was_active = config, inbound.state == 'active'
  config = {
    helper = opts.helper, state = opts.state, watch = opts.watch == true,
    inbound_sessions = opts.inbound_sessions == true, session_sync = opts.session_sync == true,
  }
  if mirror and config.session_sync and config.helper == previous.helper and config.state == previous.state then
    for key, value in pairs(config) do previous[key] = value end
    config = previous
    inbound.too_old = false
    activate()
    return
  end
  stop_timer()
  vim.api.nvim_clear_autocmds({ group = inbound_group })
  inbound = { state = 'inactive', too_old = false }
  stop_watch()
  stop_live()
  if was_active and (not config.inbound_sessions or previous.helper ~= config.helper or previous.state ~= config.state) then
    leave(previous)
  end
  watch.refresh = nil
  if not config.inbound_sessions then blocked = {} end
  if mirror then require('straps.relay').set(nil); mirror = nil end
  if config.session_sync then
    local settings = config
    mirror = require('straps_messenger.session').new({
      active = function()
        if settings ~= config or not state_exists(settings) then return false end
        activate()
        return inbound.state == 'active'
      end,
      run = function(command, input, done, failed) run(command, input, done, settings, nil, nil, failed) end,
      id = random_id, now = now_ms, title = session_title, thread = thread_id, warn = warn, refresh = schedule_refresh,
      valid_utf8 = valid_utf8, clock = function() return vim.uv.now() end,
    })
    require('straps.relay').set(mirror)
  end
  newest_seen = nil
  vim.api.nvim_create_autocmd('VimLeavePre', {
    group = vim.api.nvim_create_augroup('straps_messenger.watch', { clear = true }), callback = stop_watch,
  })
  if config.inbound_sessions then
    vim.api.nvim_create_autocmd('FocusGained', { group = inbound_group, callback = function() activate() end })
    local function on_event(pattern, callback)
      vim.api.nvim_create_autocmd('User', { group = inbound_group, pattern = pattern, callback = function(args)
        callback(type(args.data) == 'table' and args.data.bufnr or nil)
        schedule_refresh()
      end })
    end
    on_event('StrapsStatusChanged', function() end)
    on_event('StrapsBlocked', function(buf) if buf then blocked[buf] = true end end)
    on_event('StrapsUnblocked', function(buf) if buf then blocked[buf] = nil end end)
    activate()
  elseif config.watch then
    start_watch(config)
  end
  local commands = {
    MessengerDraft = { function(args) draft(args.args ~= '' and args.args or ' ') end, { nargs = '?', desc = 'open a message draft' } },
    MessengerReply = { function(args) draft(' ', args.args) end, { nargs = 1, desc = 'draft a reply to a message' } },
    MessengerSend = { function(args)
      if args.range > 0 then
        send_text(table.concat(vim.api.nvim_buf_get_lines(0, args.line1 - 1, args.line2, false), '\n'),
          draft_buffers[vim.api.nvim_get_current_buf()] or nil)
      else
        local buf = vim.api.nvim_get_current_buf()
        if draft_buffers[buf] == nil then return notify('Select lines or open MessengerDraft first') end
        send_text(table.concat(vim.api.nvim_buf_get_lines(buf, 0, -1, false), '\n'), draft_buffers[buf] or nil)
      end
    end, { range = true, desc = 'confirm and send the range or the current draft' } },
    MessengerReceive = { function() receive('receive') end, { desc = 'fetch new messages' } },
    MessengerWatch = { function()
      activate()
      local report = watch_reports[watch.status]
      if config.inbound_sessions then report = report .. '. Phone sessions: ' .. M.status() end
      if (inbound.pending or 0) > 0 then report = report .. '. ' .. counted(inbound.pending, 'envelope') .. ' pending for the relay' end
      inform(report)
    end, { desc = 'report the state of the message watch' } },
    MessengerInbox = { function(args)
      if args.args == '' then return receive('inbox') end
      if not args.args:match('^[0-9]+$') then return notify('Inbox offset must be a nonnegative decimal integer') end
      receive('inbox', args.args)
    end, { nargs = '?', desc = 'list saved messages, from an optional offset' } },
    MessengerRetry = { function() run('retry', '', function() inform('Retry finished') end) end,
      { desc = 'submit the pending envelopes now, in order' } },
  }
  for name, spec in pairs(commands) do
    spec[2].force = true
    spec[2].desc = 'straps-messenger: ' .. spec[2].desc
    vim.api.nvim_create_user_command(name, spec[1], spec[2])
  end
end

return M
