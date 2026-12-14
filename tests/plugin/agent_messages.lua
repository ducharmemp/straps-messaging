local root = vim.fn.fnamemodify(debug.getinfo(1, 'S').source:sub(2), ':p:h:h:h')
vim.opt.rtp:prepend(root)
vim.opt.rtp:prepend(vim.env.STRAPS_ROOT or (root .. '/../straps'))
local registry = require('straps.registry')
local state = require('straps.state')
local loop = require('straps.loop')
local messenger = require('straps_messenger')
local dir = vim.fn.tempname()
require('straps').config.session_dir = dir
require('straps.provider').register()
local count = 0
local function check(value, message)
  count = count + 1
  if count == tonumber(vim.env.MESSENGER_INVERT) then value = not value end
  assert(value, 'assertion ' .. count .. ': ' .. message)
end
local function setup(enabled)
  messenger.setup({ helper = '/test/messenger', state = dir, agent_messages = enabled })
end
setup(nil)
check(not registry.get('tool.message_app') and not registry.get('tool.ask_app'), 'tools absent by default')
check(not pcall(setup, 'true'), 'opt-in requires boolean true')
setup(true)
local send = registry.get('tool.message_app')
local ask = registry.get('tool.ask_app')
check(send and ask and not send.read and not ask.read, 'both tools registered without read-only classification')
check(send.capability == 'agent_tool' and ask.capability == 'agent_tool', 'both tools declare unknown-tool permission classification')
setup(true)
check(registry.get(send.name).identity == send.identity and registry.get(ask.name).identity == ask.identity, 'repeat setup preserves identities')
registry.define({ name = 'hook.confirm', kind = 'hook', source = 'return function() return true end' })
registry.define({ name = 'fn.provider', kind = 'fn', source = 'return function(_, ctx) return _G.messenger_test_provider(ctx) end' })
local mid = ('a'):rep(32)
local receipt = vim.json.encode({ status = 'sent', id = mid })
local record = { id = ('b'):rep(32), reply_to = mid, text = 'Free text\n:lua error("not a command")' }
local unrelated = { id = ('c'):rep(32), text = 'unrelated' }
local question = { question = 'Which?', context = 'Context on phone', choices = { 'first option', 'second option' } }
local calls, result, buf, stop_after_resolve, raced
local real_system = vim.system
vim.system = function(argv, opts, cb)
  if argv[1] ~= '/test/messenger' then return real_system(argv, opts, cb) end
  local p = { argv = argv, opts = opts, exit = cb, kill = function(self) self.killed = true end }
  calls[#calls + 1] = p
  return p
end
local other = state.new_session()
assert(state.set_session_title(vim.api.nvim_buf_get_name(other), 'Other visible session'))
vim.api.nvim_set_current_buf(other)
local function start(tool, input, title, rename, session)
  calls, result, raced = {}, nil, false
  buf = session or state.new_session()
  local path = vim.api.nvim_buf_get_name(buf)
  if title then assert(state.set_session_title(path, title)) end
  state.append_text(buf, 'fixture')
  _G.messenger_test_provider = function(ctx)
    local await = ctx.await
    ctx.await = function(begin)
      if rename then assert(state.set_session_title(path, rename)); rename = nil end
      return await(function(resolve)
        begin(function(...)
          resolve(...)
          if stop_after_resolve then
            stop_after_resolve, raced = false, true
            loop.stop(buf)
          end
        end)
      end)
    end
    result = { pcall(registry.call, 'tool.' .. tool, input, ctx) }
    return { stop_reason = 'end_turn', content = { { type = 'text', text = 'done' } } }
  end
  loop.start(buf)
end
local function wait(fn)
  assert(vim.wait(2500, fn, 1), 'fixture timed out: ' .. vim.inspect(result) .. '\n' .. table.concat(vim.api.nvim_buf_get_lines(buf, 0, -1, false), '\n'))
end
local function process(i, command)
  wait(function() return calls[i] or not loop.running(buf) end)
  local p = calls[i]
  local expected = { '/test/messenger', '--state', dir, command }
  if command == 'reply' then expected[5] = mid end
  assert(p and vim.deep_equal(p.argv, expected), vim.inspect(p and p.argv or result))
  return p
end
local function finish(p, output, code)
  if p.opts.stdout then p.opts.stdout(nil, output) end
  p.exit({ code = code or 0, signal = 0, stdout = output, stderr = '' })
end
local function idle()
  wait(function() return not loop.running(buf) end)
  assert(result, 'provider did not finish the tool call')
  return tostring(result[2])
end
local function received_question(title, rename)
  start('ask_app', question, title, rename)
  local p = process(1, 'send-tracked')
  finish(p, receipt)
  return p
end
start('message_app', { text = 'literal\nupdate' }, 'Original 任務', 'Renamed session')
local p = process(1, 'send-tracked')
local thread = vim.json.decode(p.opts.stdin).thread_id
check(type(thread) == 'string' and #thread == 32 and thread:match('^[0-9a-f]+$'), 'thread has 32 lowercase hex digits')
check(vim.deep_equal(vim.json.decode(p.opts.stdin), { text = 'literal\nupdate', from = 'Original 任務', thread_id = thread })
  and state.session_title(vim.api.nvim_buf_get_name(buf)) == 'Renamed session', 'update snapshots the sending session title before await')
finish(p, receipt)
local text = idle()
check(result[1] and text:find(mid, 1, true) and #calls == 1, 'message_app returns accepted ID without waiting')
local original = buf
local function update(session)
  start('message_app', { text = 'update' }, 'Renamed session', nil, session)
  local call = process(1, 'send-tracked')
  finish(call, receipt)
  idle()
  return vim.json.decode(call.opts.stdin).thread_id
end
local second = update()
check(second and second ~= thread, 'sessions with the same title have distinct threads')
check(update(original) == thread, 'a renamed session keeps its thread after another session sends')
local path = dir .. '/rolled.straps'
vim.api.nvim_buf_set_name(original, path)
local max_title = ('🔔'):rep(2048)
start('ask_app', question, max_title, 'Renamed question', original)
p = process(1, 'send-tracked')
check(vim.json.decode(p.opts.stdin).thread_id == thread, 'questions keep the update thread after a transcript path change')
finish(p, receipt)
check(vim.json.decode(p.opts.stdin).from == max_title and state.session_title(vim.api.nvim_buf_get_name(buf)) == 'Renamed question',
  'question snapshots the sending session title at the UTF-8 byte limit before await')
local body = vim.json.decode(p.opts.stdin).text
check(body:find(question.question, 1, true) and body:find(question.context, 1, true) and body:find(question.choices[1], 1, true) and body:find(question.choices[2], 1, true), 'app question includes context and suggested choices')
finish(process(2, 'reply'), 'null')
finish(process(3, 'receive'), vim.json.encode({ unrelated }))
finish(process(4, 'reply'), vim.json.encode(record))
text = idle()
check(result[1] and vim.deep_equal(vim.json.decode(text), record) and #calls == 4, 'answer is the correlated durable reply as data')
vim.api.nvim_buf_delete(original, { force = true })
local reopened = update(state.open_session_file(path))
check(reopened and reopened ~= thread, 'reopening a rolled-over transcript starts a new thread')
local kept_path = vim.api.nvim_buf_get_name(buf)
vim.api.nvim_buf_delete(buf, { force = true })
check(update(state.open_session_file(kept_path)) == reopened, 'reopening a transcript that was not renamed keeps its thread')
for _, bad in ipairs({ '{', vim.json.encode({ status = 'sent', id = 'bad' }), vim.json.encode({ status = 'pending', id = mid }) }) do
  start('ask_app', question)
  finish(process(1, 'send-tracked'), bad)
  text = idle():lower()
  check(not result[1] and (text:find('unknown', 1, true) or text:find('cannot confirm', 1, true)) and #calls == 1,
    'invalid receipt reports unknown outcome without resend or poll')
end
p = received_question()
check(vim.json.decode(p.opts.stdin).from == vim.fs.basename(vim.api.nvim_buf_get_name(buf)), 'question with no durable title uses the transcript basename')
finish(process(2, 'reply'), vim.json.encode(vim.tbl_extend('force', record, { reply_to = unrelated.id })))
text = idle()
check(not result[1] and text:find(mid, 1, true) and #calls == 2, 'rejects lookup result for a different question')
received_question()
finish(process(2, 'reply'), 'null')
finish(process(3, 'receive'), '', 7)
finish(process(4, 'reply'), vim.json.encode(record))
text = idle()
check(result[1] and vim.deep_equal(vim.json.decode(text), record) and #calls == 4, 'local reply survives receive error after durable save')
received_question()
finish(process(2, 'reply'), 'null')
finish(process(3, 'receive'), '', 7)
finish(process(4, 'reply'), 'null')
text = idle()
check(not result[1] and text:lower():find('receive', 1, true) and text:find(mid, 1, true) and #calls == 4,
  'failed receive with no saved reply reports the accepted question ID without resending')
start('ask_app', question)
p = process(1, 'send-tracked')
loop.stop(buf)
idle()
check(p.killed and #calls == 1, 'stopping kills the helper and ends the wait before helper exit')
finish(p, receipt)
vim.wait(25)
check(#calls == 1, 'late exit after stop does not start polling')
start('ask_app', question)
p = process(1, 'send-tracked')
stop_after_resolve = true
finish(p, receipt)
idle()
check(raced and not result[1] and #calls == 1, 'real Straps stop after resolution before continuation prevents lookup')
start('ask_app', { question = 'Reply freely?', context = 'Away from editor' })
finish(process(1, 'send-tracked'), receipt)
p = process(2, 'reply')
stop_after_resolve = true
finish(p, vim.json.encode(record))
text = idle()
check(raced and not result[1] and text:lower():find('cancel', 1, true) and #calls == 2,
  'stop after reply callback but before continuation suppresses even a valid answer')
local function until_wait(page)
  received_question()
  finish(process(2, 'reply'), 'null')
  finish(process(3, 'receive'), page or '[]')
  finish(process(4, 'reply'), 'null')
  return process(5, 'wait')
end
received_question()
finish(process(2, 'reply'), 'null')
finish(process(3, 'receive'), '[]')
finish(process(4, 'reply'), 'null')
check(vim.wait(300, function() return calls[5] end, 1) and calls[5].argv[4] == 'wait', 'the first wait starts with no pause')
p = calls[5]
loop.stop(buf)
idle()
check(p.killed and #calls == 5, 'stopping during wait kills the helper')
local defer, tick, timer, pause_ms = vim.defer_fn
local function capture_pause()
  tick, timer, pause_ms = nil, nil, nil
  vim.defer_fn = function(fn, ms)
    if ms <= 500 or ms > 1000 then return defer(fn, ms) end
    tick, timer, pause_ms = fn, vim.uv.new_timer(), ms
    return timer
  end
end
p = until_wait()
capture_pause()
finish(p, vim.json.encode({ status = 'empty' }))
wait(function() return tick end)
vim.defer_fn = defer
loop.stop(buf)
idle()
check(timer:is_closing(), 'stopping during the retry_ms pause after a fast empty wait closes it')
tick()
vim.wait(25)
check(#calls == 5, 'late timer callback after stop starts no helper')
p = until_wait()
vim.wait(300)
capture_pause()
finish(p, vim.json.encode({ status = 'empty' }))
wait(function() return tick end)
vim.defer_fn = defer
loop.stop(buf)
idle()
check(pause_ms < 750, 'the retry_ms pause subtracts the time the wait took')
p = until_wait()
messenger._timing.fast_ms = 0
capture_pause()
finish(p, vim.json.encode({ status = 'later' }))
wait(function() return calls[6] or tick end)
vim.defer_fn = defer
messenger._timing.fast_ms = 1000
check(tick and not calls[6], 'a wait result with an unknown status waits for the retry_ms pause')
loop.stop(buf)
idle()
local function answered(next_index)
  finish(process(next_index, 'reply'), 'null')
  finish(process(next_index + 1, 'receive'), '[]')
  finish(process(next_index + 2, 'reply'), vim.json.encode(record))
  return idle()
end
p = until_wait()
capture_pause()
finish(p, vim.json.encode({ status = 'ready' }))
wait(function() return calls[6] or tick end)
vim.defer_fn = defer
check(not tick and calls[6] and calls[6].argv[4] == 'reply', 'a ready wait continues to reply lookup with no timer')
text = answered(6)
check(result[1] and vim.deep_equal(vim.json.decode(text), record), 'question answered after a ready wait')
p = until_wait(vim.json.encode({ unrelated }))
capture_pause()
finish(p, vim.json.encode({ status = 'ready' }))
finish(process(6, 'reply'), 'null')
finish(process(7, 'receive'), vim.json.encode({ unrelated }))
finish(process(8, 'reply'), 'null')
wait(function() return calls[9] or tick end)
vim.defer_fn = defer
check(tick and not calls[9], 'a ready wait whose receive brings no new message waits for the retry_ms pause')
tick()
finish(process(9, 'wait'), vim.json.encode({ status = 'ready' }))
text = answered(10)
check(result[1] and vim.deep_equal(vim.json.decode(text), record), 'question answered after a throttled ready wait')
p = until_wait()
capture_pause()
finish(p, vim.json.encode({ status = 'ready' }))
finish(process(6, 'reply'), 'null')
finish(process(7, 'receive'), '[]')
finish(process(8, 'reply'), 'null')
wait(function() return calls[9] or tick end)
vim.defer_fn = defer
check(tick and not calls[9], 'a ready wait whose receive returns an empty inbox waits for the retry_ms pause')
tick()
finish(process(9, 'wait'), vim.json.encode({ status = 'ready' }))
text = answered(10)
check(result[1] and vim.deep_equal(vim.json.decode(text), record), 'question answered after a throttled ready wait on an empty inbox')
messenger._timing.fast_ms = 0
p = until_wait()
capture_pause()
finish(p, vim.json.encode({ status = 'empty' }))
wait(function() return calls[6] or tick end)
vim.defer_fn = defer
messenger._timing.fast_ms = 1000
check(not tick and calls[6] and calls[6].argv[4] == 'reply', 'a slow empty wait continues to reply lookup with no timer')
answered(6)
for _, failure in ipairs({ 'straps-message-client: unknown command', 'straps-message-client: relay wait returned 503' }) do
  p = until_wait()
  capture_pause()
  p.opts.stderr(nil, failure)
  finish(p, '', 1)
  wait(function() return tick end)
  vim.defer_fn = defer
  check(loop.running(buf) and #calls == 5, 'wait failure waits for the retry_ms pause without raising: ' .. failure)
  tick()
  text = answered(6)
  check(result[1] and vim.deep_equal(vim.json.decode(text), record), 'question still answered after wait failure: ' .. failure)
end
p = until_wait()
p.opts.stderr(nil, 'straps-message-client: relay wait returned 503')
vim.wait(1200)
capture_pause()
finish(p, '', 1)
wait(function() return calls[6] or tick end)
vim.defer_fn = defer
check(tick and not calls[6] and pause_ms == messenger._timing.retry_ms, 'a wait failure slower than retry_ms still waits the full retry_ms pause')
tick()
answered(6)
p = until_wait()
capture_pause()
finish(p, vim.json.encode({ status = 'ready' }))
finish(process(6, 'reply'), 'null')
finish(process(7, 'receive'), vim.json.encode({ unrelated }))
finish(process(8, 'reply'), 'null')
wait(function() return calls[9] or tick end)
vim.defer_fn = defer
check(not tick and calls[9] and calls[9].argv[4] == 'wait', 'a ready wait whose receive brings a new message waits again with no timer')
capture_pause()
finish(calls[9], vim.json.encode({ status = 'empty' }))
wait(function() return calls[10] or tick end)
vim.defer_fn = defer
check(tick and not calls[10], 'a fast empty wait after a ready wait waits for the retry_ms pause')
tick()
text = answered(10)
check(result[1] and vim.deep_equal(vim.json.decode(text), record), 'question answered after a fast empty wait that followed a ready wait')
local notes = {}
local notify = vim.notify
vim.notify = function(message) notes[#notes + 1] = message end
local first = { id = ('d'):rep(32), text = 'first' }
calls = {}
messenger.setup({ helper = '/test/messenger', state = dir, agent_messages = true, watch = true })
local watch_inbox = calls[1]
check(watch_inbox and watch_inbox.argv[4] == 'inbox', 'watch starts with inbox')
finish(watch_inbox, vim.json.encode({ first }))
local function latest(name, except)
  local found
  assert(vim.wait(2500, function()
    for _, call in ipairs(calls) do if call.argv[4] == name and call ~= except then found = call end end
    return found
  end, 1), 'watch did not start ' .. name)
  return found
end
local watch_wait = latest('wait')
received_question()
finish(process(2, 'reply'), 'null')
finish(process(3, 'receive'), vim.json.encode({ record, unrelated, first }))
finish(process(4, 'reply'), vim.json.encode(record))
idle()
finish(watch_wait, vim.json.encode({ status = 'ready' }))
local watch_receive = latest('receive', calls[3])
finish(watch_receive, vim.json.encode({ record, unrelated, first }))
vim.wait(2500, function() return #notes > 0 end, 1)
check(#notes == 1 and notes[1]:find('2 new', 1, true), 'ask_app receive leaves messages unseen for watch')
setup(true)
vim.notify = notify
for _, title in ipairs({ '', max_title .. 'x', 'bad\nline', 'bad\0nul', 'bad\127', 'bad\255' }) do
  start('message_app', { text = 'update' }, title)
  p = process(1, 'send-tracked')
  check(vim.json.decode(p.opts.stdin).from == vim.fs.basename(vim.api.nvim_buf_get_name(buf)), 'missing or unusable durable title uses the transcript basename')
  finish(p, receipt)
  idle()
end
for _, spec in ipairs({ { 'message_app', { text = 'update' } }, { 'ask_app', question } }) do
  for _, fields in ipairs({ { from = 'agent title' }, { thread_id = thread } }) do
    start(spec[1], vim.tbl_extend('force', spec[2], fields))
    text = idle()
    check(not result[1] and text:find('Unexpected message argument', 1, true) and #calls == 0, 'rejects supplied ' .. next(fields) .. ': ' .. spec[1])
  end
end
setup(false)
for _, spec in ipairs({ { 'message_app', { text = 'disabled' } }, { 'ask_app', question } }) do
  start(unpack(spec))
  text = idle():lower()
  check(text:find('disabled', 1, true) and #calls == 0, 'reconfigured tool refuses to start helper: ' .. spec[1])
end
vim.system = real_system
vim.fn.delete(dir, 'rf')
print('MESSENGER_ASSERTIONS=' .. count)
vim.cmd('qa!')
