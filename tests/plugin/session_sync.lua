local root = vim.fn.fnamemodify(debug.getinfo(1, 'S').source:sub(2), ':p:h:h:h')
vim.opt.rtp:prepend(root)
vim.opt.rtp:prepend(vim.env.STRAPS_ROOT or (root .. '/../straps'))
local count = 0
local function check(value, message)
  count = count + 1
  if count == tonumber(vim.env.MESSENGER_INVERT) then value = not value end
  assert(value, 'assertion ' .. count .. ': ' .. message)
end
local dir = vim.fn.tempname()
vim.fn.mkdir(dir, 'p')
vim.fn.writefile({ '{}' }, dir .. '/state.json')
vim.fn.writefile({ 'normal' }, dir .. '/mode')
local skew, frozen, wall_clock = 0, nil, vim.uv.gettimeofday
vim.uv.gettimeofday = function()
  if frozen then return frozen[1], frozen[2] end
  local seconds, microseconds = wall_clock()
  return seconds + skew, microseconds
end
local elapsed, loop_clock = 0, vim.uv.now
vim.uv.now = function() return loop_clock() + elapsed end
local fake_helper, real_system, delegate = root .. '/tests/plugin/fake-helper', vim.system, false
local function session(parent)
  local buf = vim.api.nvim_create_buf(false, true)
  vim.b[buf].straps_session, vim.b[buf].straps_parent = true, parent
  return buf
end
local parent = vim.api.nvim_get_current_buf()
vim.b[parent].straps_session = true
local child = session(parent)
local adapter, calls, launched = nil, {}, {}
package.loaded['straps.relay'] = { set = function(value) adapter = value end }
local notes = {}
vim.notify = function(text) notes[#notes + 1] = text end
local function noted(text)
  local n = 0
  for _, note in ipairs(notes) do if note:find(text, 1, true) then n = n + 1 end end
  return n
end
vim.system = function(argv, opts, cb)
  if delegate and argv[4] == 'send' then return real_system({ fake_helper, '--state', dir, 'send' }, opts, cb) end
  local job = { command = argv[4], body = opts.stdin, wait = function() end }
  launched[job.command] = (launched[job.command] or 0) + 1
  local function leave()
    if job.done then return false end
    job.done = true
    for i, other in ipairs(calls) do
      if other == job then table.remove(calls, i) end
    end
    return true
  end
  function job.write() end
  function job.finish(data)
    if not leave() then return end
    opts.stdout(nil, vim.json.encode(data))
    cb({ code = 0, signal = 0 })
  end
  local function exit_with(code, text)
    if not leave() then return end
    opts.stderr(nil, text)
    cb({ code = code, signal = 0 })
  end
  function job.fail(text) exit_with(1, text) end
  function job.reject(text) exit_with(2, text) end
  function job.kill()
    if leave() then cb({ code = 0, signal = 9 }) end
  end
  calls[#calls + 1] = job
  return job
end
local function take(command)
  local found
  assert(vim.wait(1000, function()
    for _, job in ipairs(calls) do
      if job.command == command then found = job; return true end
    end
  end, 2), command)
  return found
end
local function open_calls(command)
  local n = 0
  for _, job in ipairs(calls) do if job.command == command then n = n + 1 end end
  return n
end
local function flush()
  local done = false
  vim.schedule(function() done = true end)
  assert(vim.wait(1000, function() return done end, 1), 'scheduled work')
end
local function sync_ok(job, fields)
  job.finish(vim.tbl_extend('force', { status = 'ok', slots = 'sent', deliver = {} }, fields or {}))
end
local function quiet()
  flush()
  assert(vim.wait(2000, function()
    local waiting = false
    for _, job in ipairs(calls) do
      if job.command == 'sync' then sync_ok(job); return false end
      if job.command == 'wait' then waiting = true end
    end
    return waiting
  end, 2), 'the watch did not reach a wait')
end
local function next_sync(fields)
  local job = take('sync')
  local body = vim.json.decode(job.body)
  sync_ok(job, fields)
  return body, job.body
end
local function after(event)
  quiet()
  event()
  return next_sync()
end
local function sent(receipt)
  local job = take('send')
  local records = vim.json.decode(job.body)
  job.finish(receipt or { status = 'sent', ids = {}, pending = 0 })
  return records, job.body
end
local function item(body, id)
  for _, entry in ipairs(body.sessions) do
    if entry.thread == id then return entry end
  end
end
local function types(records)
  local result = {}
  for i, record in ipairs(records) do result[i] = record.type end
  return table.concat(result, ' ')
end
local function ms()
  local seconds, microseconds = vim.uv.gettimeofday()
  return seconds * 1000 + math.floor(microseconds / 1000)
end
local function hex(value) return type(value) == 'string' and #value == 32 and value:match('^[0-9a-f]+$') ~= nil end
local function maybe_sent()
  if not vim.wait(500, function() return open_calls('send') > 0 end, 2) then return {} end
  return (sent())
end
local fake_dir = dir .. '-fake'
vim.fn.mkdir(fake_dir, 'p')
vim.fn.writefile({ 'normal' }, fake_dir .. '/mode')
local function fake(command, stdin)
  local result = real_system({ fake_helper, '--state', fake_dir, command }, { stdin = stdin, text = true }):wait()
  return result.code, result.stdout
end
local began = ms()
local messenger = require('straps_messenger')
messenger._timing.retry_ms, messenger._timing.refresh_ms = 10, 0
check(select(2, messenger.emit(nil, 'org.ping', { n = 1 })) == 'session_sync is not active', 'emit before setup is refused')
messenger.setup({ session_sync = true, state = dir })
take('inbox').finish({})
local sync = take('sync')
local body = vim.json.decode(sync.body)
check(body.mirror == true and #body.sessions == 2, 'register unnamed parent and child')
check(vim.islist(body.waiting) and #body.waiting == 0, 'mirror sync sends an empty waiting list')
check(body.cwd == vim.fn.getcwd(-1, -1) and body.sections == nil and body.leave == nil, 'sync input carries the working directory and no sections')
check(fake('sync', sync.body) == 0, 'the fake helper process accepts the first sync input that the extension builds with session_sync')
local thread = vim.b[child].straps_messenger_thread_id
local parent_id = vim.b[parent].straps_messenger_thread_id
check(hex(thread) and hex(parent_id) and thread ~= parent_id, 'distinct live addresses')
check(item(body, thread).parent == parent_id and item(body, parent_id).parent == nil, 'a subagent item names its direct parent and a top-level item names none')
check(item(body, thread).title == 'Untitled task' and item(body, thread).status == 'unknown', 'an item carries its title and the unknown status without a run state')
check(sync.body:find('"open":[]', 1, true) ~= nil and #item(body, thread).open == 0, 'with session_sync, an item without prompts carries an empty open array')
check(item(body, thread).as_of >= began and item(body, thread).as_of <= ms() and item(body, thread).as_of % 1 == 0,
  'as_of is the wall clock in whole milliseconds')
local answers = {}
local function answer(i, text) answers[#answers + 1] = i or text; return true end
local original = adapter
local spec = { kind = 'permission', text = string.rep('π\\"', 5500), choices = { 'No', 'Yes' } }
local close = adapter.prompt(child, spec, answer)
messenger.setup({ session_sync = true, state = dir, watch = true })
check(original == adapter, 'keep pending questions across watch changes')
flush()
check(#calls == 1 and calls[1] == sync, "records wait for registration, and a refresh during a sync starts no second helper")
sync_ok(sync)
local first, first_raw = sent()
check(types(first) == 'session.info session.info session.prompt', 'one send call carries the session.info records and the prompt')
check(first[1].thread == parent_id and vim.deep_equal(first[1].body, { title = 'Untitled task' }), 'the ancestor is described first, without a parent member')
check(first[2].thread == thread and vim.deep_equal(first[2].body, { title = 'Untitled task', parent = parent_id }), 'the subagent names its direct parent')
local review = first[3]
check(review.thread == thread and vim.deep_equal(review.body, { request = review.body.request, kind = 'permission', text = spec.text,
  choices = { 'No', 'Yes' }, free = false }) and hex(review.body.request), 'the full review travels in one record')
check(not first_raw:find('STRAPS/1', 1, true) and #first_raw > #spec.text, 'a long review is not split into fragments')
local well_formed = first[1].id ~= first[2].id and first[2].id ~= first[3].id
for _, record in ipairs(first) do
  well_formed = well_formed and hex(record.id) and record.at % 1 == 0 and record.at >= began and record.at <= ms()
end
check(well_formed, 'each record carries a distinct id and the creation time')
local opened = take('sync')
local open_item = item(vim.json.decode(opened.body), thread)
check(vim.deep_equal(open_item.open, { review.body.request }) and open_item.as_of >= review.at, 'the sync after a prompt opens lists its request')
check(launched.sync == 2 and launched.wait == nil, 'a prompt that opens during a sync causes one more sync before any wait')
local function answer_record(answer_body, buf, n)
  return { type = 'session.answer', id = ('%032x'):format(n), thread = vim.b[buf].straps_messenger_thread_id, at = ms(), body = answer_body }
end
local chat = {}
require('straps.steering').deliver = function(buf, text) chat[#chat + 1] = { buf, text } end
local request = review.body.request
sync_ok(opened, { deliver = {
  answer_record({ request = request, index = 1 }, parent, 1),
  answer_record({ request = request, index = 3 }, child, 2),
  answer_record({ request = request, index = 1.5 }, child, 3),
  answer_record({ request = request, text = 'Yes' }, child, 4),
  answer_record({ request = request, index = 2, text = 'Yes' }, child, 5),
  answer_record({ request = request }, child, 6),
  answer_record({ request = ('e'):rep(32), index = 1 }, child, 7),
  answer_record({ request = request, index = 2 }, child, 8),
  answer_record({ request = request, index = 1 }, child, 9),
  { type = 'session.send', id = ('%032x'):format(10), thread = thread, at = ms(), body = { text = 'Yes' } },
} })
take('wait')
check(#answers == 1 and answers[1] == 2, 'only the first valid answer that matches the thread and the request wins')
local function dropped_answers(reason) return noted('straps-messenger: Phone answer for Untitled task dropped: ' .. (reason or '')) end
check(dropped_answers() == 8, 'each of the eight rejected phone answers shows one warning that names the session')
check(dropped_answers('the request belongs to another session') == 1, 'an answer on another thread is reported as belonging to another session')
check(dropped_answers('choice 3 is out of range for 2 choices') == 1 and dropped_answers('choice 1.5 is out of range for 2 choices') == 1,
  'an index out of range is reported with the index and the count of choices')
check(dropped_answers('the request takes no free text') == 1, 'text for a prompt without free text is reported')
check(dropped_answers('the answer must hold either a choice or a text') == 2, 'an answer with both or neither of index and text is reported')
check(dropped_answers('the request is unknown or already closed') == 2, 'an answer to an unknown request and an answer to an answered request are reported')
check(#chat == 1 and chat[1][1] == child and chat[1][2] == 'Yes', 'a session.send enters chat and no answer does')
close('Yes')
local resolved = sent()
check(#resolved == 1 and resolved[1].type == 'session.closed' and resolved[1].thread == thread
  and vim.deep_equal(resolved[1].body, { request = request, text = 'Yes' }), 'closing sends session.closed for the same request')
check(#item(next_sync(), thread).open == 0, 'the sync after a prompt closes lists no open request')
local dismiss = adapter.prompt(child, { kind = 'question', text = 'Which?', free = true }, answer)
local asked, asked_raw = sent()
local question = asked[1]
check(#asked == 1 and question.body.kind == 'question' and question.body.free == true and asked_raw:find('"choices":[]', 1, true) ~= nil,
  'a free question sends an empty choices array and no second session.info')
dismiss('dismissed')
local dismissed = sent()
check(#dismissed == 1 and dismissed[1].type == 'session.closed' and vim.deep_equal(dismissed[1].body, { request = question.body.request, text = 'dismissed' }),
  'a local dismissal sends session.closed with the request and the dismissal text')
adapter.receive(child, answer_record({ request = question.body.request, text = 'late' }, child, 11))
check(#answers == 1 and dropped_answers('the request is unknown or already closed') == 3, 'an answer after the request closed is dropped with a warning')
adapter.message(child, 'assistant', 'done')
local message = sent()[1]
check(message.type == 'session.message' and message.thread == thread and vim.deep_equal(message.body, { role = 'assistant', text = 'done' }),
  'assistant text travels as session.message')
adapter.message(child, 'harness', 'not for the phone')
adapter.message(child, 'user', '')
check(adapter.prompt(child, { kind = 'question', text = '  ', free = true }, answer) == nil, 'a prompt with blank text is not offered to the phone')
check(adapter.prompt(child, { kind = 'question', text = 'No way to answer' }, answer) == nil, 'a prompt without choices or free text is not offered')
check(adapter.prompt(child, { kind = 'survey', text = 'Which?', free = true }, answer) == nil, 'a prompt of an unknown kind is not offered')
flush()
check(open_calls('send') == 0, 'an unknown role, empty text and refused prompts send nothing')
local finish = adapter.prompt(child, { kind = 'question', text = 'Where?', free = true }, answer)
local free = sent()[1]
adapter.receive(child, answer_record({ request = free.body.request, text = ('x'):rep(8193) }, child, 12))
check(#answers == 1 and dropped_answers('the text must hold 1 to 8,192 bytes without NUL') == 1, 'a free text answer over 8,192 bytes is refused with a warning')
adapter.receive(child, answer_record({ request = free.body.request, text = 'here' }, child, 13))
check(answers[2] == 'here', 'accept free text')
finish('here')
local finished = sent()
check(#finished == 1 and finished[1].type == 'session.closed' and vim.deep_equal(finished[1].body, { request = free.body.request, text = 'here' }),
  'closing an answered question sends session.closed with the request and the answer text')
do
  local verdict = false
  local declined = adapter.prompt(child, { kind = 'question', text = 'Declined?', choices = { 'Only' } }, function()
    if verdict == 'raise' then error('answer exploded') end
    return verdict
  end)
  local declined_request = sent()[1].body.request
  adapter.receive(child, answer_record({ request = declined_request, index = 1 }, child, 14))
  check(dropped_answers('Neovim did not accept it') == 1, 'an answer that the request callback does not accept is dropped with a warning')
  adapter.receive(child, answer_record({ request = declined_request, index = 2 }, child, 15))
  check(dropped_answers('choice 2 is out of range for 1 choice') == 1, 'an index out of range for a single choice is reported in the singular')
  verdict = 'raise'
  adapter.receive(child, answer_record({ request = declined_request, index = 1 }, child, 16))
  check(dropped_answers('error: ') == 1 and noted('answer exploded') == 1, 'an answer whose request callback raises is dropped with a warning that carries the error')
  local warned = dropped_answers()
  verdict = true
  adapter.receive(child, answer_record({ request = declined_request, index = 1 }, child, 17))
  check(warned == 13 and dropped_answers() == warned, 'an accepted answer shows no warning')
  declined('Only')
  sent()
end
local prompts, closers = {}, {}
for n = 1, 17 do closers[n] = adapter.prompt(child, { kind = 'question', text = 'Question ' .. n, free = true }, answer) end
while #prompts < 17 do
  for _, record in ipairs(sent()) do prompts[#prompts + 1] = record.body.request end
end
quiet()
vim.b[child].straps_status = 'running'
local function status(value)
  vim.b[child].straps_status = value
  vim.api.nvim_exec_autocmds('User', { pattern = 'StrapsStatusChanged', data = { bufnr = child, status = value } })
end
local crowded = after(function() status('running') end)
check(item(crowded, thread).open == nil and vim.islist(item(crowded, parent_id).open),
  'a session with 17 open prompts sends no open member, and a session with none still sends an empty one')
check(item(crowded, thread).status == 'working', 'a running session reports working')
local closed_requests = {}
local function collect_closed(wanted)
  while #closed_requests < wanted do
    for _, record in ipairs(sent()) do closed_requests[#closed_requests + 1] = record.type == 'session.closed' and record.body.request or nil end
  end
end
closers[1]('cancelled')
collect_closed(1)
check(vim.deep_equal(item(next_sync(), thread).open, vim.list_slice(prompts, 2, 17)), 'with 16 open prompts, open lists them in the order they opened')
for _, closer in ipairs(closers) do closer('cancelled') end
collect_closed(17)
check(vim.deep_equal(closed_requests, prompts), 'every prompt is closed in the order it opened')
quiet()
local syncs, sends = launched.sync, launched.send
status('idle')
quiet()
check(launched.sync == syncs + 1, 'while a wait runs, one status change ends the wait and causes one sync')
check(launched.send == sends, 'a status change sends no record')
local function user(pattern, data) vim.api.nvim_exec_autocmds('User', { pattern = pattern, data = data }) end
check(item(after(function() user('StrapsBlocked', { bufnr = child, kind = 'permission' }) end), thread).status == 'blocked',
  'StrapsBlocked reports blocked')
check(item(after(function() status('running') end), thread).status == 'blocked', 'a blocked session stays blocked through a run state change')
check(item(after(function() user('StrapsUnblocked', { bufnr = child }) end), thread).status == 'working', 'StrapsUnblocked returns to the run state')
check(item(after(function() status('idle') end), thread).status == 'idle', 'an idle session reports idle')
check(item(after(function() status(nil) end), thread).status == 'unknown', 'a session without a run state reports unknown')
do
  local function sessions_json(raw) return raw:match('"sessions":(%b[])') end
  local _, steady_raw = after(function() status(nil) end)
  skew = skew + 60
  local later, later_raw = after(function() status(nil) end)
  check(sessions_json(steady_raw) ~= nil and sessions_json(later_raw) == sessions_json(steady_raw) and item(later, thread).as_of <= ms() - 60000,
    'with the clock 60 seconds later and nothing else changed, two consecutive sync inputs carry byte-identical sessions')
  local changed = after(function() status('running') end)
  check(item(changed, thread).as_of >= item(later, thread).as_of + 60000 and item(changed, parent_id).as_of == item(later, parent_id).as_of,
    'a status change gives its item a new as_of and leaves the as_of of the other items unchanged')
  skew = skew + 60
  quiet()
  local brief = adapter.prompt(child, { kind = 'question', text = 'Brief?', free = true }, answer)
  brief('gone')
  local brief_prompt = sent()[1]
  sent()
  local reopened = item(next_sync(), thread)
  check(#reopened.open == 0 and reopened.as_of > brief_prompt.at and brief_prompt.at >= item(changed, thread).as_of + 60000,
    'a prompt that opened and closed between two syncs still gives its item an as_of after the time of the prompt')
  after(function() status(nil) end)
  quiet()
  frozen = { vim.uv.gettimeofday() }
  local instant = adapter.prompt(child, { kind = 'question', text = 'Instant?', free = true }, answer)
  instant('gone')
  local instant_prompt = sent()[1]
  sent()
  local instant_item = item(next_sync(), thread)
  local instant_ms = ms()
  frozen = nil
  check(instant_prompt.at == instant_ms and #instant_item.open == 0 and instant_item.as_of == instant_prompt.at + 1,
    'a prompt that opens and closes within one millisecond of the clock gives its item an as_of one millisecond after the prompt')
  quiet()
  local bulky = adapter.prompt(child, { kind = 'question', text = 'Bulky?', free = true }, answer)
  local bulky_request = sent()[1].body.request
  bulky(('x'):rep(524288))
  local bulky_closed = maybe_sent()
  check(#bulky_closed == 1 and bulky_closed[1].type == 'session.closed' and vim.deep_equal(bulky_closed[1].body, { request = bulky_request, text = 'Closed' }),
    'a close text that would pass the record size limit travels as Closed')
  quiet()
  local lapsed = adapter.prompt(child, { kind = 'question', text = 'Lapsed?', choices = { 'Yes' } }, answer)
  local lapsed_prompt = sent()[1]
  check(vim.deep_equal(item(next_sync(), thread).open, { lapsed_prompt.body.request }), 'an open prompt is listed before the pairing disappears')
  quiet()
  vim.fn.delete(dir .. '/state.json')
  local before_lapse, answered = dropped_answers(), #answers
  adapter.receive(child, answer_record({ request = lapsed_prompt.body.request, index = 1 }, child, 18))
  check(#answers == answered and dropped_answers('session sync is not active') == 1 and dropped_answers() == before_lapse + 1,
    'a phone answer that arrives while the pairing is absent is dropped with a warning')
  lapsed('gone')
  flush()
  check(open_calls('send') == 0 and open_calls('sync') == 0, 'closing a prompt while the pairing is absent queues no session.closed and starts no sync')
  vim.fn.writefile({ '{}' }, dir .. '/state.json')
  local resumed = item(after(function() user('StrapsStatusChanged', { bufnr = child }) end), thread)
  flush()
  check(#resumed.open == 0 and resumed.as_of > lapsed_prompt.at and open_calls('send') == 0,
    'after the pairing returns, the next sync lists the prompt as closed with a later as_of, and no session.closed follows')
end
quiet()
adapter.message(child, 'assistant', 'first queued')
local queued = { status = 'queued', ids = {}, pending = 1, error = 'relay returned 503' }
sent(queued)
adapter.message(child, 'assistant', 'second queued')
local second = sent(queued)
check(#second == 1 and second[1].body.text == 'second queued', 'a queued record is not sent again, and the next record goes in the next call')
check(noted('The relay did not accept session records (relay returned 503)') == 1, 'a relay outage warns once')
adapter.message(child, 'assistant', 'accepted')
sent()
adapter.message(child, 'assistant', 'queued again')
sent(queued)
flush()
check(noted('The relay did not accept session records') == 2, 'a later relay outage warns again')
local defer, retry = vim.defer_fn, nil
vim.defer_fn = function(fn, delay)
  if delay == 5000 then retry = fn; return end
  return defer(fn, delay)
end
adapter.message(child, 'assistant', 'fails once')
local failing = take('send')
local refused = vim.json.decode(failing.body)
failing.fail('helper broke')
check(vim.wait(1000, function() return retry ~= nil end, 2), 'a failed send schedules a retry')
adapter.message(child, 'assistant', 'after failure')
flush()
check(open_calls('send') == 0, 'records wait behind a failed send')
retry()
local again = sent()
check(#again == 2 and vim.deep_equal(again[1], refused[1]) and again[2].body.text == 'after failure',
  'the retry sends the same record, with its id and time, and the later record in one call')
check(noted('Session sync send failed. Retrying: Helper failed (1): helper broke') == 1, 'a failed send warns')
adapter.message(child, 'assistant', 'unreadable receipt')
local unreadable = take('send')
retry = nil
unreadable.finish({ status = 'later' })
check(vim.wait(1000, function() return retry ~= nil end, 2) and noted('Session sync send failed. Retrying: Invalid send receipt') == 1,
  'a receipt with an unknown status counts as a failure')
vim.defer_fn = defer
retry()
check(sent()[1].body.text == 'unreadable receipt', 'a record with an unreadable receipt is sent again')
do
  local delays, again = {}, nil
  vim.defer_fn = function(fn, delay)
    if delay < 5000 then return defer(fn, delay) end
    delays[#delays + 1], again = delay, fn
  end
  local function fail(reason)
    local attempt = #delays + 1
    take('send').fail(reason)
    assert(vim.wait(1000, function() return #delays == attempt end, 2), 'a failed send schedules a retry')
  end
  local down, other = 'Session sync send failed. Retrying: Helper failed (1): relay down', 'Session sync send failed. Retrying: Helper failed (1): no route'
  adapter.message(child, 'assistant', 'fails eight times')
  for _ = 1, 8 do
    fail('relay down')
    again()
  end
  check(vim.deep_equal(delays, { 5000, 10000, 20000, 40000, 80000, 160000, 300000, 300000 }),
    'a send that fails with the same error is retried after 5 seconds, then after twice the last delay, up to 5 minutes')
  check(noted(down) == 1, 'a send error that repeats warns once')
  fail('no route')
  check(delays[9] == 5000 and noted(other) == 1, 'a different send error warns and starts the delay again at 5 seconds')
  again()
  fail('no route')
  again()
  check(delays[10] == 10000 and sent()[1].body.text == 'fails eight times', 'the retry after the doubled delay sends the record')
  adapter.message(child, 'assistant', 'fails after a success')
  fail('no route')
  check(delays[11] == 5000 and noted(other) == 2, 'a successful send resets the delay and the remembered error')
  again()
  sent()
  vim.defer_fn = defer
end
vim.api.nvim_buf_delete(child, { force = true })
child = session(parent)
quiet()
thread = nil
local quiet_session = session()
vim.api.nvim_buf_set_name(quiet_session, 'task://Quiet session')
local with_quiet = after(function() user('StrapsStatusChanged', { bufnr = quiet_session, status = 'idle' }) end)
local quiet_id = vim.b[quiet_session].straps_messenger_thread_id
thread = vim.b[child].straps_messenger_thread_id
check(item(with_quiet, quiet_id).title == 'task://Quiet session' and item(with_quiet, thread).parent == parent_id, 'new sessions are listed')
flush()
check(open_calls('send') == 0, 'a session without a record sends no session.info')
adapter.message(child, 'user', 'second child')
local described = sent()
check(types(described) == 'session.info session.message' and described[1].thread == thread and described[1].body.parent == parent_id,
  'the first record of a thread follows its session.info, and a described ancestor is not described again')
vim.api.nvim_buf_set_name(child, 'task://Renamed child')
local renamed_sync = after(function() status('running') end)
local renamed = sent()
check(#renamed == 1 and renamed[1].type == 'session.info' and renamed[1].thread == thread
  and vim.deep_equal(renamed[1].body, { title = 'task://Renamed child', parent = parent_id }) and item(renamed_sync, thread).title == 'task://Renamed child',
  'a title change sends one session.info with the new title')
vim.api.nvim_buf_set_name(quiet_session, 'task://Quiet renamed')
after(function() status('idle') end)
flush()
check(open_calls('send') == 0, 'an unchanged title sends no session.info, and a renamed session without records sends none')
local foster = session()
vim.b[child].straps_parent = foster
local moved_sync = after(function() status('running') end)
local foster_id = vim.b[foster].straps_messenger_thread_id
local moved = sent()
check(types(moved) == 'session.info session.info' and moved[1].thread == foster_id and moved[1].body.parent == nil
  and moved[2].thread == thread and moved[2].body.parent == foster_id, 'a parent change describes the new ancestor first, then the session')
check(item(moved_sync, thread).parent == foster_id, 'the sync item names the new parent')
vim.api.nvim_buf_delete(foster, { force = true })
local orphaned = after(function() status('idle') end)
check(item(orphaned, thread).parent == foster_id and item(orphaned, foster_id) == nil, 'a session keeps its parent after the parent closes')
adapter.message(child, 'assistant', 'after parent closed')
check(types(sent()) == 'session.message', 'a closed parent causes no new session.info')
quiet()
local middle = session(child)
local leaf = session(middle)
adapter.message(leaf, 'user', 'nested')
adapter.message(child, 'assistant', 'passes')
local passing = sent()
check(#passing == 1 and passing[1].body.text == 'passes', 'a registered thread sends while records of unregistered threads wait')
local nested_sync = take('sync')
local mid_id, leaf_id = vim.b[middle].straps_messenger_thread_id, vim.b[leaf].straps_messenger_thread_id
check(open_calls('send') == 0, 'records of unregistered threads wait for the sync that names them')
sync_ok(nested_sync)
local nested = sent()
check(types(nested) == 'session.info session.info session.message' and nested[1].thread == mid_id and nested[1].body.parent == thread
  and nested[2].thread == leaf_id and nested[2].body.parent == mid_id and nested[3].thread == leaf_id and nested[3].body.text == 'nested',
  'one send carries the ancestor, then the direct parent link, then the text')
do
  quiet()
  local stepparent = session()
  vim.b[leaf].straps_parent = stepparent
  adapter.message(leaf, 'assistant', 'moved')
  flush()
  check(open_calls('send') == 0, 'a session.info waits while the session.info of the parent it names is held, and so do the records behind it')
  after(function() status('idle') end)
  local step_id = vim.b[stepparent].straps_messenger_thread_id
  local stepped = maybe_sent()
  check(types(stepped) == 'session.info session.info session.message' and stepped[1].thread == step_id and stepped[2].thread == leaf_id
    and stepped[2].body.parent == step_id and stepped[3].body.text == 'moved',
    'once a sync registers the parent, its session.info goes first, then the session.info that names it, then the message')
  quiet()
  local doomed = session()
  adapter.message(doomed, 'assistant', 'last words')
  local doomed_id = vim.b[doomed].straps_messenger_thread_id
  vim.api.nvim_buf_delete(doomed, { force = true })
  check(item(next_sync(), doomed_id) == nil, 'a session wiped before the sync runs is not in the sync input')
  local orphans = maybe_sent()
  check(types(orphans) == 'session.info session.message' and orphans[1].thread == doomed_id and orphans[2].body.text == 'last words',
    'the records of a thread that no sync registered go out once its buffer is wiped')
  quiet()
  local kin = session(child)
  local settle_kin = adapter.prompt(kin, { kind = 'question', text = 'Kin?', free = true }, answer)
  next_sync()
  sent()
  settle_kin('done')
  sent()
  check(vim.deep_equal(adapter._state(kin), { reported = true, parents = true, prompted = true }) and adapter.prompts(kin) > 0
    and adapter.prompt_at(kin) ~= nil, 'a session with a parent and a prompt holds session.info, parent and prompt state for its buffer')
  quiet()
  vim.api.nvim_buf_delete(kin, { force = true })
  after(function() status('idle') end)
  check(vim.deep_equal(adapter._state(kin), { reported = false, parents = false, prompted = false }) and adapter.prompts(kin) == 0
    and adapter.prompt_at(kin) == nil, 'the sync after a buffer is wiped releases its session.info, parent and prompt state')
  local plain = session()
  local plain_first = after(function() status('idle') end)
  local plain_id = vim.b[plain].straps_messenger_thread_id
  local plain_as_of = item(plain_first, plain_id).as_of
  vim.api.nvim_buf_delete(plain, { force = true })
  after(function() status('idle') end)
  skew = skew + 60
  local reborn = session()
  vim.b[reborn].straps_messenger_thread_id = plain_id
  local reborn_item = item(after(function() status('idle') end), plain_id)
  check(reborn_item ~= nil and reborn_item.as_of >= plain_as_of + 60000,
    'the sync after a buffer is wiped releases its as_of stamp: a new buffer that takes the thread gets a new as_of')
  vim.api.nvim_buf_delete(reborn, { force = true })
  local throng = {}
  for n = 1, 66 do throng[n] = session() end
  local throng_body, throng_raw = after(function() status('idle') end)
  local throng_listed = 0
  for _, buf in ipairs(throng) do
    if item(throng_body, vim.b[buf].straps_messenger_thread_id) then throng_listed = throng_listed + 1 end
  end
  check(throng_listed == 66 and #throng_body.sessions > 66 and throng_body.mirror == true and noted('left off the phone') == 0,
    'with session_sync, one Neovim lists more than 64 sessions with mirror set, and shows no notice')
  local unmirrored = vim.json.decode(throng_raw)
  unmirrored.mirror = nil
  check(fake('sync', throng_raw) == 0 and fake('sync', vim.json.encode(unmirrored)) == 1,
    'the fake helper process accepts the sync input with more than 64 sessions, and refuses the same input without mirror')
  for _, buf in ipairs(throng) do vim.api.nvim_buf_delete(buf, { force = true }) end
  local stuck = session()
  quiet()
  adapter.message(stuck, 'assistant', 'waits for sync')
  local function failed_sync()
    take('sync').fail('sync broke')
    take('wait')
    status('idle')
  end
  messenger._timing.backoff_ms = 10
  elapsed = elapsed + 60000
  failed_sync()
  local stall = ' waiting), because sync fails: Helper failed (1): sync broke'
  check(noted(stall) == 0, 'records that waited 60 seconds through a failed sync cause no warning yet')
  elapsed = elapsed + 1
  failed_sync()
  check(noted('straps-messenger: Session records have waited more than 60 seconds for the phone (2' .. stall) == 1,
    'records that waited more than 60 seconds through a failed sync cause one warning with the count waiting and the sync error')
  failed_sync()
  check(noted(stall) == 1, 'a further failed sync does not repeat the warning')
  sync_ok(take('sync'))
  messenger._timing.backoff_ms = 30000
  check(types(maybe_sent()) == 'session.info session.message', 'the waiting records go out after a sync succeeds')
end
quiet()
adapter.message(child, 'assistant', 'm0')
local busy = take('send')
for n = 1, 70 do adapter.message(child, 'assistant', 'm' .. n) end
busy.finish({ status = 'sent', ids = {}, pending = 0 })
local full = sent()
check(#full == 64 and full[1].body.text == 'm1' and full[64].body.text == 'm64', 'one send call carries at most 64 records, in order')
local rest = sent()
check(#rest == 6 and rest[1].body.text == 'm65' and rest[6].body.text == 'm70', 'the remaining records follow in the next call')
local emitted_id = messenger.emit(child, 'org.note', { n = 1 })
local emitted = sent()
check(#emitted == 1 and emitted[1].id == emitted_id and emitted[1].type == 'org.note' and emitted[1].thread == thread
  and vim.deep_equal(emitted[1].body, { n = 1 }), 'emit with a buffer sends a record on its thread and returns the record id')
local loose_id = messenger.emit(nil, 'org.ping', {})
local loose, loose_raw = sent()
check(#loose == 1 and loose[1].id == loose_id and loose[1].thread == nil and loose_raw:find('"body":{}', 1, true) ~= nil,
  'emit without a buffer sends a record without a thread, and an empty body is an object')
local late = session()
local late_emit = messenger.emit(late, 'org.note', { late = true })
flush()
check(hex(late_emit) and open_calls('send') == 0, 'emit for an unregistered session waits for registration')
local process_group = require('straps.process_group')
local listed_roots = process_group.roots
process_group.roots = function() return { { pid = 201, bufnr = parent }, { pid = 202, bufnr = child } } end
sync_ok(take('sync'), { live_ms = 60000 })
local live_job = take('live')
local roots_path = ('%s/roots-%s.json'):format(dir, vim.g.straps_messenger_instance)
check(vim.deep_equal(vim.json.decode(table.concat(vim.fn.readfile(roots_path))).roots, { { pid = 201, thread = parent_id }, { pid = 202, thread = thread } }),
  'with session_sync on, a subagent process belongs to the subagent thread')
live_job.finish({ status = 'ended' })
process_group.roots = listed_roots
local late_records = sent()
check(types(late_records) == 'session.info org.note' and late_records[2].id == late_emit, 'an emitted record follows the session.info of its thread')
for _, kind in ipairs({ 'session.custom', 'note', 'note.extra' }) do
  check(select(2, messenger.emit(child, kind, { n = 1 })) == 'the session and note types belong to straps-messenger', 'emit refuses the type ' .. kind)
end
for _, kind in ipairs({ '', 'Upper', ('a'):rep(65), 'two words', 5 }) do
  check(select(2, messenger.emit(child, kind, { n = 1 })):find('type must hold 1 to 64 characters', 1, true) ~= nil,
    'emit refuses a malformed type: ' .. tostring(kind))
end
check(select(2, messenger.emit(nil, 'machine.watch', { n = 1 })) == 'only the phone sends machine.watch', 'emit refuses the type machine.watch')
check(hex(messenger.emit(nil, ('a'):rep(64), { n = 1 })) and hex(messenger.emit(nil, 'sessions', { n = 1 })) and hex(messenger.emit(nil, 'notes', { n = 1 })),
  'emit accepts a 64-character type and types that only resemble the reserved ones')
sent()
check(select(2, messenger.emit(child, 'org.note', { 1, 2 })):find('body must be a table that encodes as a JSON object', 1, true) ~= nil, 'emit refuses a list body')
check(select(2, messenger.emit(child, 'org.note', 'text')):find('body must be a table', 1, true) ~= nil, 'emit refuses a body that is not a table')
do
  local function nest(levels)
    local body = {}
    local inner = body
    for _ = 2, levels do
      inner.a = {}
      inner = inner.a
    end
    inner.n = 1
    return body
  end
  local function refusal(body) return select(2, messenger.emit(child, 'org.note', body)) end
  check(refusal({ [2] = 1 }) == 'body must be a table that encodes as a JSON object' and refusal({ 1, k = 2 }) == refusal({ [2] = 1 }),
    'emit refuses a top-level table with a key that is not a string')
  check(refusal({ a = { [2] = 1 } }) == 'body holds a list with holes', 'emit refuses a body that holds a list with holes')
  check(refusal({ a = { b = { 1, k = 2 } } }) == 'body holds a table that mixes list and string keys', 'emit refuses a body that holds a table with list and string keys')
  check(refusal(nest(33)) == 'body nests deeper than 32 levels', 'emit refuses a body nested 33 levels')
  local deep_id = messenger.emit(child, 'org.note', nest(32))
  local listed_id = messenger.emit(child, 'org.note', { a = { 1, { b = {} } } })
  local shaped = sent()
  check(hex(deep_id) and hex(listed_id) and #shaped == 2 and vim.deep_equal(shaped[1].body, nest(32)) and vim.deep_equal(shaped[2].body, { a = { 1, { b = {} } } }),
    'emit accepts a body nested 32 levels and a body that holds a list without holes')
end
check(select(2, messenger.emit(vim.api.nvim_create_buf(false, true), 'org.note', { n = 1 })) == 'buf must be nil or a loaded Straps session buffer',
  'emit refuses a buffer that is not a session')
check(select(2, messenger.emit(nil, 'org.note', { text = ('x'):rep(524288) })) == 'record exceeds 524,288 encoded bytes', 'emit refuses an oversized record')
flush()
check(open_calls('send') == 0, 'a refused emit sends nothing')
adapter.message(child, 'assistant', ('x'):rep(524288))
check(noted('A session.message record over 524,288 encoded bytes was not sent to the phone.') == 1 and open_calls('send') == 0,
  'an oversized session record is reported and not queued')
do
  quiet()
  local accepted = { status = 'sent', ids = {}, pending = 0 }
  local name = 'task://Renamed child'
  adapter.message(child, 'assistant', 'r0')
  local gate = take('send')
  for n = 1, 3 do adapter.message(child, 'assistant', 'r' .. n) end
  gate.finish(accepted)
  local together = take('send')
  local refusals = noted('The helper refused')
  together.reject('straps-message-client: record 2 of type session.message breaks the record rules')
  local alone = take('send')
  local alone_records = vim.json.decode(alone.body)
  check(#vim.json.decode(together.body) == 3 and #alone_records == 1 and alone_records[1].body.text == 'r1' and noted('The helper refused') == refusals,
    'a call of three records that the helper refuses with status 2 is followed by a call with the first record alone, without a warning')
  alone.finish(accepted)
  local second = take('send')
  adapter.message(child, 'assistant', 'r4')
  second.reject('straps-message-client: record 1 of type session.message breaks the record rules')
  local third = take('send')
  local third_records = vim.json.decode(third.body)
  check(vim.json.decode(second.body)[1].body.text == 'r2' and #third_records == 1 and third_records[1].body.text == 'r3',
    'a single record that the helper refuses with status 2 is dropped, and the next record of the refused call goes alone')
  check(noted('straps-messenger: The helper refused a session.message record for ' .. name .. ', and the phone does not receive it: '
    .. 'Helper failed (2): straps-message-client: record 1 of type session.message breaks the record rules') == 1
    and noted('The helper refused') == refusals + 1, 'a dropped record causes one warning that names its type and its session title')
  third.finish(accepted)
  local fourth = sent()
  check(#fourth == 1 and fourth[1].body.text == 'r4', 'a record queued behind a dropped record is sent')
  adapter.message(child, 'assistant', 'b0')
  gate = take('send')
  for n = 1, 3 do adapter.message(child, 'assistant', n .. ('x'):rep(400000)) end
  gate.finish(accepted)
  local large, large_raw = sent()
  local beyond = sent()
  check(#large == 2 and #large_raw > 800000 and #large_raw <= 900000 and #beyond == 1 and beyond[1].body.text:sub(1, 1) == '3',
    'one send call carries at most 900,000 encoded bytes, and the record beyond them goes in the next call')
  local not_utf8 = ' holds text that is not valid UTF-8, and the phone does not receive it.'
  adapter.message(child, 'assistant', 'bad \255 byte')
  check(noted('A session.message for ' .. name .. not_utf8) == 1, 'a message whose text is not valid UTF-8 is dropped with a warning')
  check(adapter.prompt(child, { kind = 'question', text = 'surrogate \237\160\128', free = true }, answer) == nil
    and noted('A session.prompt for ' .. name .. not_utf8) == 1, 'a prompt whose text is not valid UTF-8 is not offered, with a warning')
  check(adapter.prompt(child, { kind = 'question', text = 'Which?', choices = { 'ok', 'overlong \192\128' } }, answer) == nil
    and noted('A session.prompt for ' .. name .. not_utf8) == 2, 'a prompt with a choice that is not valid UTF-8 is not offered, with a warning')
  check(adapter.prompt(child, { kind = 'question', text = 'cut \226\130', choices = { '\172 joined' } }, answer) == nil
    and noted('A session.prompt for ' .. name .. not_utf8) == 3, 'the text and each choice of a prompt are checked apart')
  check(adapter.prompt(child, { kind = 'question', text = ' \t\r\n', free = true }, answer) == nil,
    'a prompt whose text holds only space, tab, LF and CR is not offered')
  check(select(2, messenger.emit(child, 'org.note', { t = '\255' })) == 'body holds text that is not valid UTF-8',
    'emit refuses a body with text that is not valid UTF-8')
  check(select(2, messenger.section('org', { t = '\255' })) == 'body holds text that is not valid UTF-8',
    'section refuses a body with text that is not valid UTF-8')
  flush()
  check(open_calls('send') == 0, 'a record refused before the queue starts no send')
  local vertical = adapter.prompt(child, { kind = 'question', text = '\11', free = true }, answer)
  local vertical_record = sent()[1]
  check(type(vertical) == 'function' and vertical_record.type == 'session.prompt' and vertical_record.body.text == '\11',
    'a prompt whose text holds a character other than space, tab, LF and CR is offered')
  vertical('\255')
  check(sent()[1].body.text == 'Closed', 'a close text that is not valid UTF-8 travels as Closed')
  quiet()
  local log = dir .. '/calls'
  local function logged()
    local entries = {}
    if vim.fn.filereadable(log) == 1 then
      for _, line in ipairs(vim.fn.readfile(log)) do
        local whole, entry = pcall(vim.json.decode, line)
        if whole then entries[#entries + 1] = vim.json.decode(entry.stdin) end
      end
    end
    return entries
  end
  refusals = noted('The helper refused')
  delegate = true
  adapter.message(child, 'assistant', 'f0')
  adapter.message(child, 'assistant', 'f1')
  adapter.message(child, 'assistant', ('"'):rep(200000))
  adapter.message(child, 'assistant', 'f3')
  assert(vim.wait(30000, function() return #logged() == 5 end, 20), 'five fake helper send calls')
  delegate = false
  adapter.message(child, 'assistant', 'f4')
  local after_fake = sent()
  local seen = logged()
  local shape = {}
  for i, records in ipairs(seen) do shape[i] = #records .. records[1].body.text:sub(1, 2) end
  check(table.concat(shape, ' ') == '1f0 3f1 1f1 1"" 1f3' and #after_fake == 1 and after_fake[1].body.text == 'f4',
    'against the fake helper, a call with one record over the stream limits is sent again record by record, and the queue continues')
  check(noted('The helper refused a session.message record for ' .. name
    .. ', and the phone does not receive it: Helper failed (2): straps-message-client: records exceed the stream limits') == 1
    and noted('The helper refused') == refusals + 1, 'the record over the stream limits is dropped with one warning')
  local function fake_send(stdin)
    return real_system({ fake_helper, '--state', dir, 'send' }, { stdin = stdin, text = true }):wait().code
  end
  local function note(members) return vim.json.encode({ vim.tbl_extend('force', { type = 'note', body = { text = 'x' } }, members) }) end
  local hex32 = ('ab'):rep(16)
  check(fake_send(note({ body = { text = 'x', reply = 'manual-id' } })) == 2 and fake_send(note({ body = { text = 'x', reply = hex32 } })) == 0,
    'the fake helper refuses a reply that is not 32 hexadecimal characters with status 2')
  check(fake_send(note({ id = 'short' })) == 2 and fake_send(note({ id = hex32 })) == 0,
    'the fake helper refuses an id that is not 32 hexadecimal characters with status 2')
  local padded = note({})
  check(fake_send(padded .. (' '):rep(1048576 - #padded)) == 0 and fake_send(padded .. (' '):rep(1048577 - #padded)) == 2,
    'the fake helper accepts 1 MiB of input and refuses one byte more with status 2')
  check(fake_send('[{"type":"note","body":{"text":"\255"}}]') == 2 and fake_send('{') == 2, 'the fake helper refuses invalid UTF-8 and invalid JSON with status 2')
  local function nested(levels) return '[{"type":"org.x","body":{"a":' .. ('['):rep(levels - 3) .. (']'):rep(levels - 3) .. '}}]' end
  local repeated, repeated_in_body = '[{"type":"org.x","type":"org.x","body":{}}]', '[{"type":"org.x","body":{"a":1,"a":2}}]'
  check(fake_send(note({ thread = hex32 })) == 2 and fake_send(note({})) == 0, 'the fake helper refuses a note that carries a thread with status 2')
  check(fake_send(repeated) == 2 and fake_send(repeated_in_body) == 0,
    'the fake helper refuses a repeated record member name with status 2, and accepts a repeated name inside a body')
  check(fake_send(nested(127)) == 0 and fake_send(nested(128)) == 2, 'the fake helper accepts 127 levels of nesting and refuses 128 with status 2')
  local real_helper = vim.env.MESSENGER_REAL_HELPER
  if real_helper and real_helper ~= '' then
    local real_state = dir .. '-real/state'
    vim.fn.mkdir(dir .. '-real', 'p')
    local provisioned = real_system({ real_helper, '--state', real_state, 'provision', 'https://localhost:1', '127.0.0.1:9' }, { text = true }):wait()
    local paired = real_system({ real_helper, '--state', real_state, 'init' },
      { stdin = vim.json.encode(vim.json.decode(provisioned.stdout).editor), text = true }):wait()
    assert(paired.code == 0, 'the real helper did not take the pairing: ' .. paired.stderr)
    local function real_send(stdin) return real_system({ real_helper, '--state', real_state, 'send' }, { stdin = stdin, text = true }):wait().code end
    check(real_send(note({ thread = hex32 })) == 2 and real_send(note({})) == 0 and real_send(repeated) == 2 and real_send(repeated_in_body) == 0
      and real_send(nested(127)) == 0 and real_send(nested(128)) == 2,
      'the real helper gives the same send status as the fake helper for a note with a thread, a repeated member name and 128 levels of nesting')
    vim.fn.delete(dir .. '-real', 'rf')
  end
end
do
  local clock, runs, warnings, ids = 0, {}, {}, 0
  local function thread_of(buf) return ('%032x'):format(1000000 + buf) end
  local function stub()
    warnings = {}
    return require('straps_messenger.session').new({
      active = function() return true end,
      run = function(_, input, done) runs[#runs + 1] = { records = vim.json.decode(input), done = done } end,
      id = function()
        ids = ids + 1
        return ('%032x'):format(ids)
      end,
      now = ms, title = function(buf) return 'Stub ' .. buf end, thread = thread_of,
      warn = function(text) warnings[#warnings + 1] = text end, refresh = function() end,
      valid_utf8 = function() return true end, clock = function() return clock end,
    })
  end
  local function accept()
    local run = table.remove(runs, 1)
    run.done('{"status":"sent"}')
    return run.records
  end
  local function accept_all()
    local all = {}
    while #runs > 0 do vim.list_extend(all, accept()) end
    return all
  end
  local function of_thread(records, buf)
    return vim.tbl_filter(function(record) return record.thread == thread_of(buf) end, records)
  end
  local function yes() return true end
  local question = { kind = 'question', text = 'Kept?', free = true }
  local one, two, unlisted = session(), session(), session()
  local both = { { thread = thread_of(one) }, { thread = thread_of(two) } }
  local dropped_text = ' for the phone dropped, oldest session messages first, because more than 4,096 records or 8 MiB waited in Neovim.'

  local full = stub()
  full.synced(both)
  full.message(one, 'assistant', 'g0')
  full.prompt(one, question, yes)
  for n = 1, 4096 do full.message(one, 'assistant', 'm' .. n) end
  flush()
  check(#warnings == 1 and warnings[1] == '3 queued records' .. dropped_text, 'a queue that passes 4,096 records shows one warning with the count dropped')
  clock = clock + 1000
  local defer, deferred = vim.defer_fn, nil
  vim.defer_fn = function(fn, delay) deferred = { fn = fn, delay = delay } end
  full.message(one, 'assistant', 'm4097')
  full.message(one, 'assistant', 'm4098')
  vim.defer_fn = defer
  flush()
  check(#warnings == 1 and deferred ~= nil and deferred.delay == 59000, 'records dropped within a minute of a warning cause none until the minute ends')
  deferred.fn()
  check(#warnings == 2 and warnings[2] == '2 queued records' .. dropped_text, 'the delayed warning names the count dropped since the warning before it')
  clock = clock + 60000
  full.message(one, 'assistant', 'm4099')
  flush()
  check(#warnings == 3 and warnings[3] == '1 queued record' .. dropped_text, 'a record dropped a minute after a warning causes a warning at once')
  local in_flight = accept()
  local next_call = runs[1].records
  check(types(in_flight) == 'session.info session.message' and in_flight[2].body.text == 'g0' and #next_call == 64
    and next_call[1].type == 'session.prompt' and next_call[2].body.text == 'm7',
    'the records of the send call in flight and the session.prompt stay, and the oldest session.message records are dropped')
  local remaining = accept_all()
  check(#remaining == 4094 and remaining[#remaining].body.text == 'm4099', 'the queue keeps 4,096 records, the newest messages among them')

  local mixed = stub()
  mixed.synced(both)
  mixed.message(one, 'assistant', 'g1')
  mixed.prompt(one, question, yes)
  for n = 1, 4096 do mixed.emit(nil, 'org.ping', { n = n }) end
  flush()
  accept()
  check(#warnings == 1 and warnings[1] == '3 queued records' .. dropped_text and runs[1].records[1].type == 'session.prompt'
    and runs[1].records[2].type == 'org.ping' and runs[1].records[2].body.n == 4,
    'with no session.message queued, the oldest records of other types are dropped before a session.prompt')
  accept_all()

  local strict = stub()
  strict.synced(both)
  strict.prompt(one, question, yes)
  strict.prompt(two, question, yes)
  for _ = 2, 2048 do strict.prompt(one, question, yes)('done') end
  flush()
  check(#warnings == 1 and warnings[1] == '2 queued records' .. dropped_text and vim.deep_equal(strict.open(thread_of(two)), {})
    and #strict.open(thread_of(one)) == 1,
    'with only session.info, session.prompt and session.closed queued, the oldest of them are dropped, and a dropped prompt is no longer open')
  accept()
  strict.message(two, 'assistant', 'again')
  local described = of_thread(accept_all(), two)
  check(types(described) == 'session.info session.message' and described[2].body.text == 'again',
    'a session whose session.info was dropped is described again before its next record')

  local heavy = stub()
  heavy.synced(both)
  heavy.message(one, 'assistant', 'g2')
  for n = 1, 20 do heavy.message(one, 'assistant', n .. ':' .. ('x'):rep(400000)) end
  flush()
  check(#warnings == 0, '20 queued messages of 400,000 bytes cause no drop')
  heavy.message(one, 'assistant', '21:' .. ('x'):rep(400000))
  flush()
  accept()
  local weighed = accept_all()
  check(#warnings == 1 and warnings[1] == '1 queued record' .. dropped_text and #weighed == 20 and weighed[1].body.text:sub(1, 2) == '2:',
    'a queue that passes 8 MiB drops its oldest session.message')

  local slow = stub()
  slow.synced({ both[1] })
  slow.message(one, 'assistant', 'listed')
  slow.message(unlisted, 'assistant', 'w1')
  slow.message(unlisted, 'assistant', 'w2')
  clock = clock + 60000
  slow.sync_failed('Helper failed (1): down')
  check(#warnings == 0, 'records that waited 60 seconds for registration cause no warning at a failed sync')
  clock = clock + 1
  slow.sync_failed('Helper failed (1): down')
  check(#warnings == 1
    and warnings[1] == 'Session records have waited more than 60 seconds for the phone (3 waiting), because sync fails: Helper failed (1): down',
    'records that waited more than 60 seconds cause one warning that counts the records of unregistered sessions only')
  slow.sync_failed('Helper failed (1): down')
  check(#warnings == 1, 'the next failed sync does not repeat the warning')
  slow.synced({ both[1] })
  slow.sync_failed('Helper failed (1): later')
  check(#warnings == 2 and vim.endswith(warnings[2], '(3 waiting), because sync fails: Helper failed (1): later'),
    'after a sync succeeded, a later failed sync warns again')
  runs = {}
  for _, buf in ipairs({ one, two, unlisted }) do vim.api.nvim_buf_delete(buf, { force = true }) end
end
messenger.setup({ state = dir })
check(adapter == nil, 'disconnect on disable')
check(select(2, messenger.emit(nil, 'org.ping', { n = 1 })) == 'session_sync is not active', 'emit without session_sync is refused')
check(select(2, messenger.section('org', { n = 1 })) == 'inbound_sessions is off', 'section without inbound_sessions is refused')
vim.fn.delete(dir, 'rf')
print('MESSENGER_ASSERTIONS=' .. count)
