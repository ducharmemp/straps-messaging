local M = {}
local config
local mirror
local limit = 1024 * 1024
local text_limit = 65536
local received_text_limit = 8192
local helper_timeout = 65000
local fast_limit = 3
local error_limit = 3
local body_prefix = '│ '
local body_namespace = vim.api.nvim_create_namespace('straps_messenger.body')
local draft_buffers = {}
local registered_tool
local tool_source = "return function(input) return require('straps_messenger').agent_draft(input) end"
local newest_seen
local watch = { generation = 0, status = 'off', fast_empties = 0, errors = { wait = 0, sync = 0 }, sync = false }
local unsupported_message = 'Watch stopped (relay or helper does not support waiting)'
local retrying_message = 'Watch retrying after errors'
local inbound = { state = 'inactive', too_old = false }
local inbound_group = vim.api.nvim_create_augroup('straps_messenger.inbound', { clear = false })
local waiting = {}
local questions = 0
local watch_receives = 0
local waiters = {}
local syncing = { running = 0, after = {} }
local more_limit = 16
local session_limit = 64
local title_limit = 256
local title_cells = 27
M._timing = { retry_ms = 1000, backoff_ms = 30000, fast_ms = 1000, unpaired_ms = 60000, poll_ms = 60000, retry_limit_ms = 60000 }

local function notify(message)
  vim.notify(message, vim.log.levels.ERROR, { title = 'Messenger' })
end

local function warn(message)
  vim.notify(message, vim.log.levels.WARN, { title = 'Messenger' })
end

local wakes = 0
local function wake()
  wakes = wakes + 1
  local list = waiters
  waiters = {}
  for _, resolve in ipairs(list) do resolve() end
  for _, question in pairs(waiting) do
    if question.resume then question.resume() end
  end
end

local function set_status(status)
  watch.status = status
  wake()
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

local start_failure = 'Cannot start helper: '

local function run(command, input, done, settings, offset, on_timeout, on_error)
  on_error = on_error or notify
  settings = settings or config
  if not settings then return notify('Call setup first') end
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
      if result.code ~= 0 then return on_error('Helper failed (' .. result.code .. '): ' .. table.concat(errors)) end
      if result.signal ~= 0 then return on_error('Helper stopped by signal ' .. result.signal) end
      done(table.concat(chunks))
    end)
  end)
  if not ok then on_error(start_failure .. tostring(result)); return end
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
  return buf
end

local function send_text(text, reply_to)
  if not valid_text(text) then return notify('Message must contain 1–65536 bytes without NUL') end
  scratch('send-review', vim.split(text, '\n', { plain = true }), false)
  local body = { text = text, reply_to = reply_to }
  local settings = config
  vim.ui.select({ 'Cancel', 'Send' }, { prompt = 'Send this full message?\n' .. text }, function(choice)
    if choice ~= 'Send' then return end
    run('send', vim.json.encode(body), function() vim.notify('Message sent', vim.log.levels.INFO) end, settings)
  end)
end

local function valid_id(id)
  return type(id) == 'string' and #id == 32 and id:match('^[0-9a-f]+$') ~= nil
end

local function valid_received_message(message)
  if type(message) ~= 'table' or not valid_id(message.id) or type(message.text) ~= 'string'
    or #message.text > received_text_limit or (message.reply_to ~= nil and not valid_id(message.reply_to))
    or (message.thread_id ~= nil and not valid_id(message.thread_id)) then
    return false
  end
  for field in pairs(message) do
    if field ~= 'id' and field ~= 'text' and field ~= 'reply_to' and field ~= 'thread_id' then return false end
  end
  return true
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
    local ok, messages = pcall(vim.json.decode, output)
    if not ok or not vim.islist(messages) then return notify('Invalid helper message array') end
    if settings == config and (offset == nil or tonumber(offset) == 0) then
      newest_seen = newest_id(messages)
    end
    local lines, body_rows = {}, {}
    local invalid = false
    for _, message in ipairs(messages) do
      if valid_received_message(message) then
        if #lines > 0 then lines[#lines + 1] = '' end
        lines[#lines + 1] = vim.json.encode({ id = message.id, reply_to = message.reply_to, thread_id = message.thread_id })
        lines[#lines + 1] = ''
        for _, line in ipairs(vim.split(message.text, '\n', { plain = true })) do
          body_rows[#body_rows + 1] = #lines
          lines[#lines + 1] = line
        end
      else
        invalid = true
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

function M.agent_draft(input)
  if not config or not config.agent_drafts then error('Agent drafts are disabled') end
  if type(input) ~= 'table' or not valid_text(input.text) then error('Invalid draft text') end
  local buf = draft(input.text, input.reply_to)
  if not buf then error('Invalid draft') end
  return 'Draft opened for human review. No message was sent.'
end

local app_tools = {
  message_app = {
    doc = 'Send an occasional update to the paired Android app. The user must refresh the app to read it.',
    properties = { text = { type = 'string' } }, required = { 'text' },
  },
  ask_app = {
    doc = 'Ask a question on the paired Android app. Include context for answering away from the editor. Wait for a reply; choices are suggestions. A reply that quotes the question is the user\'s answer to it, and it approves only what its text says. A result with a note field is a message from the user that did not quote the question. It may not answer the question, and it approves only what its text says.',
    properties = { question = { type = 'string' }, context = { type = 'string' }, choices = { type = 'array', items = { type = 'string' } } },
    required = { 'question', 'context' },
  },
}

local function app_settings(name, input, ctx)
  assert(config and config.agent_messages, 'Agent messages are disabled')
  assert(type(input) == 'table', 'Expected message arguments')
  for field in pairs(input) do assert(app_tools[name].properties[field], 'Unexpected message argument') end
  assert(ctx and ctx.await and ctx.on_cancel and ctx.cancelled, 'Expected a cancellable Straps context')
  return config
end

local function check_active(ctx)
  assert(not ctx.cancelled(), 'App message cancelled')
end

local function helper(ctx, settings, command, input, id)
  check_active(ctx)
  local output, err = ctx.await(function(resolve)
    local process = run(command, input, resolve, settings, id, nil, function(reason) resolve(nil, reason) end)
    if process then
      ctx.on_cancel(function()
        pcall(process.kill, process, 9)
        resolve(nil, 'App message cancelled')
      end)
    end
  end)
  check_active(ctx)
  return output, err
end

local function app_text(text)
  assert(valid_text(text) and #text <= received_text_limit, 'Message must contain 1–8192 bytes without NUL')
  return text
end

local utf_range = vim.lpeg.utfR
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

local function nothing_sent(reason)
  error('Nothing was sent. ' .. reason .. '. See :help straps-messenger-quickstart', 0)
end

local function submit(ctx, settings, text)
  local body = vim.json.encode({ text = app_text(text), from = sender_title(ctx.bufnr), thread_id = thread_id(ctx.bufnr) })
  assert(#body <= 49152, 'Message exceeds the 49152-byte JSON payload limit')
  if not state_exists(settings) then nothing_sent('This machine is not paired with a phone: ' .. settings.state .. ' holds no pairing') end
  local output, err = helper(ctx, settings, 'send-tracked', body)
  if err and vim.startswith(err, start_failure) then nothing_sent(err) end
  local ok, receipt = pcall(vim.json.decode, output or '')
  if not ok or type(receipt) ~= 'table' or receipt.status ~= 'sent' or not valid_id(receipt.id)
    or vim.tbl_count(receipt) ~= 2 then
    error('Cannot confirm delivery. Do not resend without checking the app. ' .. (err or 'Invalid send receipt'))
  end
  return receipt.id
end

function M.message_app(input, ctx)
  local settings = app_settings('message_app', input, ctx)
  return 'Relay accepted message ' .. submit(ctx, settings, input.text)
end

local function question_text(input)
  local parts = { app_text(input.question), '\n\nContext:\n', app_text(input.context) }
  if input.choices ~= nil then
    assert(type(input.choices) == 'table' and vim.islist(input.choices), 'Expected an array of choices')
    local length = #table.concat(parts)
    for i, choice in ipairs(input.choices) do
      local line = (i == 1 and '\n\nChoices:\n' or '\n') .. i .. '. ' .. app_text(choice)
      length = length + #line
      assert(length <= received_text_limit, 'Formatted question exceeds 8192 bytes')
      parts[#parts + 1] = line
    end
  end
  return table.concat(parts)
end

local unquoted_note = 'The user sent this message to the session without quoting the question. It may not answer the question.'

local function lookup(ctx, settings, id)
  local output, err = helper(ctx, settings, 'reply', '', id)
  local ok, record = pcall(vim.json.decode, output or '')
  if ok and record == vim.NIL then return end
  if ok and valid_received_message(record) and record.reply_to == id then return vim.json.encode(record) end
  error('Reply lookup failed for accepted question ' .. id .. '. No resend occurred. ' .. (err or 'Invalid reply record'))
end

local function pause(ctx, ms, question)
  ctx.await(function(resolve)
    local timer = vim.defer_fn(resolve, math.max(0, ms))
    local function stop()
      if not timer:is_closing() then timer:stop(); timer:close() end
      resolve()
    end
    if question then question.resume = function() if question.interrupts() then stop() end end end
    ctx.on_cancel(stop)
  end)
  if question then question.resume = nil end
  check_active(ctx)
end

local function waiter_mode(settings)
  return settings == config and config.inbound_sessions and inbound.state == 'active' and watch.sync
    and watch.status == 'running'
end

local function wait_wake(ctx)
  ctx.await(function(resolve)
    waiters[#waiters + 1] = resolve
    ctx.on_cancel(function() resolve() end)
  end)
  check_active(ctx)
end

local function cut_cells(text, cells)
  if vim.fn.strdisplaywidth(text) <= cells then return text end
  text = vim.fn.strcharpart(text, 0, cells - 1)
  while vim.fn.strdisplaywidth(text) > cells - 1 do text = vim.fn.strcharpart(text, 0, vim.fn.strchars(text) - 1) end
  return text .. '…'
end

local function retry_later(ctx, question, ms)
  if not question.failure_noticed then
    question.failure_noticed = true
    warn('ask_app in ' .. cut_cells(sender_title(ctx.bufnr), title_cells) .. ': relay error, still waiting.')
  end
  if question.interrupts() then return end
  pause(ctx, math.min(M._timing.retry_limit_ms, ms), question)
end

local function recovered(ctx, question)
  question.receive_failures, question.wait_failed = 0, false
  if not question.failure_noticed or question.recovery_noticed then return end
  question.recovery_noticed = true
  warn('ask_app in ' .. cut_cells(sender_title(ctx.bufnr), title_cells) .. ': relay back, still waiting.')
end

local function await_reply(ctx, settings, id, question)
  local head, woken
  while not question.message do
    local seen = wakes
    local saved = lookup(ctx, settings, id)
    if saved then return saved end
    if waiter_mode(settings) then
      recovered(ctx, question)
      if wakes == seen then wait_wake(ctx) end
      head, woken = nil, nil
      goto continue
    end
    local output = helper(ctx, settings, 'receive', '')
    question.watch_receives = watch_receives
    saved = lookup(ctx, settings, id)
    if saved then return saved end
    local ok, messages = pcall(vim.json.decode, output or '')
    if not ok or type(messages) ~= 'table' or not vim.islist(messages) then
      woken = nil
      question.receive_failures = question.receive_failures + 1
      retry_later(ctx, question, M._timing.retry_ms * 2 ^ (question.receive_failures - 1))
      goto continue
    end
    question.receive_failures = 0
    if not question.wait_failed then recovered(ctx, question) end
    local fresh = newest_id(messages)
    if woken and fresh == head then pause(ctx, M._timing.retry_ms) end
    head = fresh
    local start = vim.uv.hrtime()
    local result, err = helper(ctx, settings, 'wait', '')
    local status = wait_status(result)
    local elapsed = elapsed_ms(start)
    woken = status == 'ready'
    if woken or status == 'empty' then
      recovered(ctx, question)
      if not woken and fast(elapsed) then pause(ctx, M._timing.retry_ms - elapsed) end
    elseif err and err:find('unknown command', 1, true) then
      pause(ctx, M._timing.retry_ms)
    else
      question.wait_failed = true
      retry_later(ctx, question, M._timing.retry_ms)
    end
    ::continue::
  end
end

local deliver_records

local function close_question(id, question, returns_message)
  if question.closed then return end
  question.closed, waiting[id] = true, nil
  local message = question.message
  if message and not returns_message then vim.schedule(function() deliver_records({ message }) end) end
end

function M.ask_app(input, ctx)
  local settings = app_settings('ask_app', input, ctx)
  local id = submit(ctx, settings, question_text(input))
  questions = questions + 1
  local question = { ctx = ctx, order = questions, receive_failures = 0, wait_failed = false, watch_receives = watch_receives }
  question.interrupts = function()
    return question.message or question.watch_receives ~= watch_receives or waiter_mode(settings)
  end
  waiting[id] = question
  local forget = ctx.on_cancel(function() close_question(id, question) end, true)
  local ok, result = pcall(await_reply, ctx, settings, id, question)
  if forget then forget() end
  local message = question.message
  close_question(id, question, ok and not result)
  if not ok then error(result, 0) end
  if result then return result end
  if message.reply_to == id then return vim.json.encode(message) end
  return vim.json.encode(vim.tbl_extend('force', message, { note = unquoted_note }))
end

local function new_count(page)
  local count = 0
  for _, message in ipairs(page) do
    if newest_seen and type(message) == 'table' and message.id == newest_seen then
      return count > 0 and tostring(count) or nil
    end
    if type(message) ~= 'table' or message.thread_id == nil then count = count + 1 end
  end
  if count == 0 then return nil end
  return #page >= 16 and count .. '+' or tostring(count)
end

local function stop_watch()
  watch.generation = watch.generation + 1
  if watch.process and (watch.command == 'wait' or watch.command == 'inbox') then pcall(watch.process.kill, watch.process, 9) end
  watch.process, watch.command, watch.fast_empties, watch.errors, watch.sync = nil, nil, 0, { wait = 0, sync = 0 }, false
  set_status('off')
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

local function listed_sessions()
  local seen, list, duplicates, excluded = {}, {}, {}, {}
  for _, buf in ipairs(top_sessions()) do
    local id = thread_id(buf)
    if seen[id] then
      duplicates[#duplicates + 1] = buf
    elseif config.session_sync or #list < session_limit then
      seen[id] = true
      list[#list + 1] = { thread_id = id, title = utf8_cut(sender_title(buf), title_limit) }
    else
      seen[id] = true
      excluded[#excluded + 1] = buf
    end
  end
  report_change('duplicates', duplicates, 'Sessions left off the phone because another session holds their thread: ')
  report_change('excluded', excluded, 'Sessions left off the phone because 64 more recently focused sessions are listed: ')
  return list
end

local function sync_input(settings, leave)
  local body = { instance = instance(), pid = vim.fn.getpid(), sessions = {}, waiting = {} }
  if leave then
    body.leave = true
    return vim.json.encode(body)
  end
  if settings.session_sync then body.mirror = true end
  body.sessions = listed_sessions()
  for id in pairs(waiting) do body.waiting[#body.waiting + 1] = id end
  body.waiting = vim.list_slice(body.waiting, 1, session_limit)
  return vim.json.encode(body)
end

local function sync_result(output)
  local ok, result = pcall(vim.json.decode, output or '')
  if not ok or type(result) ~= 'table' or result.status ~= 'ok' or type(result.slot) ~= 'string' then return nil end
  for _, field in ipairs({ 'cut', 'deliver', 'undeliverable' }) do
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

local function undelivered(thread, buf, reason)
  warn('Phone message for ' .. phone_name(thread, buf) .. ' not delivered (' .. reason_text(reason)
    .. '). It stays in :MessengerInbox.')
end

local function claim(record, buf)
  local chosen
  for id, question in pairs(waiting) do
    if question.ctx.bufnr == buf and not question.message and not question.ctx.cancelled()
      and (record.reply_to == id or record.reply_to == nil and (not chosen or question.order > chosen.order)) then
      chosen = question
    end
  end
  if not chosen then return false end
  chosen.message = record
  wake()
  return true
end

deliver_records = function(records)
  local steering = require('straps.steering')
  local invalid = false
  for _, record in ipairs(records) do
    if not valid_received_message(record) or not record.thread_id then
      invalid = true
    else
      local buf = session_of(record.thread_id)
      if not buf then
        undelivered(record.thread_id, nil, 'unlisted')
      elseif not (mirror and mirror.receive(buf, record)) and not vim.startswith(record.text, 'STRAPS-ANSWER/1 ') and not claim(record, buf) then
        local ok, err = pcall(steering.deliver, buf, record.text, function(result, reason)
          if result == 'refused' then
            undelivered(record.thread_id, buf, reason)
          elseif result == 'dropped' then
            undelivered(record.thread_id, buf, 'session stopped before the message could steer it')
          elseif result == 'appended' then
            warn('Phone message for ' .. sender_title(buf) .. ' is in the transcript, and no run started'
              .. (reason and (' (' .. reason .. ')') or '') .. '. It goes with the next send.')
          end
        end)
        if not ok then undelivered(record.thread_id, buf, 'error: ' .. tostring(err)) end
      end
    end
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

local function handle_sync(result)
  if result.slot == 'failed' or result.slot == 'retrying' then
    inbound.slot = 'retrying'
    if type(result.slot_error) == 'string' and result.slot_error ~= inbound.slot_error then
      inbound.slot_error = result.slot_error
      notify('Session list not published; retrying: ' .. result.slot_error)
    end
  elseif result.slot == 'unsupported' then
    if inbound.slot ~= 'unsupported' then
      notify('The relay does not support session lists, so the phone lists no sessions. Upgrade the relay.')
    end
    inbound.slot, inbound.slot_error = 'unsupported', nil
  else
    inbound.slot, inbound.slot_error = nil, nil
  end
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
    warn(result.stale_seq .. ' phone message(s) dropped as repeats. Either the pairing was imported again after'
      .. ' the app lost its state (pair again), or the relay served old records (for example from a restored backup).')
  end
  if type(result.pruned_new) == 'number' and result.pruned_new > 0 then
    warn(result.pruned_new .. ' unread phone message(s) were pruned from the full inbox.')
  end
  for _, item in ipairs(result.undeliverable) do
    local record = type(item) == 'table' and item.record
    undelivered(type(record) == 'table' and record.thread_id or nil, nil, type(item) == 'table' and item.reason or nil)
  end
end

local function begin_sync()
  syncing.running = syncing.running + 1
end

local function end_sync()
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

local function leave_now(settings)
  pcall(function()
    vim.system({ settings.helper, '--state', settings.state, 'sync' }, { stdin = sync_input(settings, true), text = true })
      :wait(3000)
  end)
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
  inbound.state = 'inactive'
  drop_leave_autocmd()
  start_timer()
  wake()
end

local function start_watch(settings)
  local generation = watch.generation
  local polling = false
  set_status('running')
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
  end
  local then_sync
  local function healthy(kind)
    watch.errors[kind] = 0
    if watch.status == 'retrying' and watch.errors.wait < error_limit and watch.errors.sync < error_limit then
      set_status(polling and 'unsupported' or 'running')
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
      set_status('retrying')
      notify(retrying_message .. ': ' .. reason)
    end
    later(M._timing.backoff_ms, step)
  end
  local step_wait
  local step_receive
  local function unsupported(message)
    set_status('unsupported')
    notify(message)
    if watch.sync then
      polling = true
      later(M._timing.poll_ms, step_receive)
    end
  end
  local function page(output)
    local ok, messages = pcall(vim.json.decode, output)
    if ok and vim.islist(messages) then return messages end
  end
  local function too_old(next)
    inbound.too_old, inbound.state = true, 'inactive'
    drop_leave_autocmd()
    watch.sync = false
    notify('Phone sessions need a straps-message-client with the sync command, built from the same'
      .. ' straps-message-protocol revision as this extension; ' .. settings.helper .. ' is older.')
    wake()
    if settings.watch then return next() end
    stop_watch()
  end
  local function step_sync(next, depth)
    depth = depth or 1
    local result
    local built, body = pcall(sync_input, settings)
    if not built then return failure('sync', 'Cannot build the session list: ' .. tostring(body), next) end
    begin_sync()
    launch('sync', function()
      if not result then return failure('sync', 'Invalid sync result', next) end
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
      failure('sync', reason, next)
    end, body, function(output)
      end_sync()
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
      if messages then watch_receives = watch_receives + 1 end
      wake()
      if not messages then return failure('wait', 'Invalid helper message array', step_receive) end
      local count = new_count(messages)
      newest_seen = newest_id(messages)
      healthy('wait')
      if count and settings.watch then
        vim.notify(count .. ' new message(s). Run :MessengerInbox', vim.log.levels.INFO, { title = 'Messenger' })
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
    if polling then return later(M._timing.poll_ms, step_receive) end
    local start = vim.uv.hrtime()
    launch('wait', function(output)
      wake()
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
      wake()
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
    group = inbound_group, callback = function() leave_now(settings) end,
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

local watch_reports = {
  running = 'Watch running',
  retrying = retrying_message,
  unsupported = unsupported_message,
  off = 'Watch off',
}

local function register_app_tools()
  local registry = require('straps.registry')
  for name, tool in pairs(app_tools) do
    local existing = registry.get('tool.' .. name)
    assert(not existing or tool.identity and existing.identity == tool.identity,
      'tool.' .. name .. ' already exists; refusing to replace registry permissions')
  end
  for name, tool in pairs(app_tools) do
    if not registry.get('tool.' .. name) then
      local entry = registry.define({
        name = 'tool.' .. name, kind = 'tool', capability = 'agent_tool', doc = tool.doc, write = true,
        input_schema = { type = 'object', properties = tool.properties, required = tool.required, additionalProperties = false },
        source = "return function(input, ctx) return require('straps_messenger')." .. name .. '(input, ctx) end',
      }, { scope = 'global' })
      tool.identity = entry.identity
    end
  end
end
M.defaults = { helper = 'straps-message-client', state = vim.fn.stdpath('state') .. '/straps-messenger' }

local function absolute(value)
  return type(value) == 'string' and value:sub(1, 1) == '/' and not value:find('\0', 1, true)
end

function M.setup(opts)
  opts = vim.tbl_extend('force', M.defaults, opts or {})
  assert(absolute(opts.helper) or type(opts.helper) == 'string' and opts.helper ~= '' and not opts.helper:find('[/%z]'),
    'helper must be an absolute path or a command name on PATH')
  assert(absolute(opts.state), 'state must be an absolute path')
  assert(opts.agent_drafts == nil or type(opts.agent_drafts) == 'boolean', 'agent_drafts must be boolean')
  assert(opts.agent_messages == nil or type(opts.agent_messages) == 'boolean', 'agent_messages must be boolean')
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
  if opts.agent_drafts then
    local registry = require('straps.registry')
    local existing = registry.get('tool.messenger_draft')
    assert(not existing or (registered_tool and existing.identity == registered_tool.identity),
      'tool.messenger_draft already exists; refusing to replace registry permissions')
    if not existing then registered_tool = registry.define({
      name = 'tool.messenger_draft', kind = 'tool', capability = 'agent_tool',
      doc = 'Open a message draft for a human. Does not send or run a helper.',
      input_schema = { type = 'object', properties = { text = { type = 'string' }, reply_to = { type = 'string' } }, required = { 'text' }, additionalProperties = false },
      source = tool_source,
    }, { scope = 'global' }) end
  end
  if opts.agent_messages then register_app_tools() end
  local previous, was_active = config, inbound.state == 'active'
  config = {
    helper = opts.helper, state = opts.state, agent_drafts = opts.agent_drafts == true,
    agent_messages = opts.agent_messages == true, watch = opts.watch == true,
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
  if was_active and (not config.inbound_sessions or previous.helper ~= config.helper or previous.state ~= config.state) then
    leave(previous)
  end
  watch.refresh = nil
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
      id = random_id, title = sender_title, thread = thread_id, warn = warn,
      refresh = function()
        if watch.refresh then return end
        watch.refresh = true
        if watch.command == 'wait' and watch.process then pcall(watch.process.kill, watch.process, 9) end
      end,
    })
    require('straps.relay').set(mirror)
  end
  newest_seen = nil
  vim.api.nvim_create_autocmd('VimLeavePre', {
    group = vim.api.nvim_create_augroup('straps_messenger.watch', { clear = true }), callback = stop_watch,
  })
  if config.inbound_sessions then
    vim.api.nvim_create_autocmd('FocusGained', { group = inbound_group, callback = function() activate() end })
    activate()
  elseif config.watch then
    start_watch(config)
  end
  local commands = {
    MessengerDraft = { function(args) draft(args.args ~= '' and args.args or ' ') end, { nargs = '?' } },
    MessengerReply = { function(args) draft(' ', args.args) end, { nargs = 1 } },
    MessengerSend = { function(args)
      if args.range > 0 then
        send_text(table.concat(vim.api.nvim_buf_get_lines(0, args.line1 - 1, args.line2, false), '\n'),
          draft_buffers[vim.api.nvim_get_current_buf()] or nil)
      else
        local buf = vim.api.nvim_get_current_buf()
        if draft_buffers[buf] == nil then return notify('Select lines or open MessengerDraft first') end
        send_text(table.concat(vim.api.nvim_buf_get_lines(buf, 0, -1, false), '\n'), draft_buffers[buf] or nil)
      end
    end, { range = true } },
    MessengerReceive = { function() receive('receive') end, {} },
    MessengerWatch = { function()
      activate()
      local report = watch_reports[watch.status]
      if config.inbound_sessions then report = report .. '. Phone sessions: ' .. M.status() end
      vim.notify(report, vim.log.levels.INFO, { title = 'Messenger' })
    end, {} },
    MessengerInbox = { function(args)
      if args.args == '' then return receive('inbox') end
      if not args.args:match('^[0-9]+$') then return notify('Inbox offset must be a nonnegative decimal integer') end
      receive('inbox', args.args)
    end, { nargs = '?' } },
    MessengerRetry = { function()
      local settings = config
      vim.ui.select({ 'Cancel', 'Retry' }, { prompt = 'Retry previously approved pending messages?' }, function(choice)
        if choice == 'Retry' then run('retry', '', function() vim.notify('Retry finished', vim.log.levels.INFO) end, settings) end
      end)
    end, {} },
  }
  for name, spec in pairs(commands) do
    spec[2].force = true
    vim.api.nvim_create_user_command(name, spec[1], spec[2])
  end
end

return M
