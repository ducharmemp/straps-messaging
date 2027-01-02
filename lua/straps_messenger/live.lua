local M = {}
local private_mode = 384
local output_limit = 65536
M.retry_ms = 30000
M.stop_ms = 3000

local function write_private(path, text)
  local temp = ('%s.%d.tmp'):format(path, vim.uv.hrtime())
  local file = vim.uv.fs_open(temp, 'wx', private_mode)
  if not file then return false end
  local written = vim.uv.fs_write(file, text)
  vim.uv.fs_close(file)
  if written == #text and vim.uv.fs_rename(temp, path) then return true end
  vim.uv.fs_unlink(temp)
  return false
end

local function process_group()
  local ok, module = pcall(require, 'straps.process_group')
  if ok and type(module.roots) == 'function' and type(module.on_roots_changed) == 'function' then return module end
end

function M.new(settings, instance, thread_of, warn)
  local groups = process_group()
  local path = ('%s/roots-%s.json'):format(settings.state, instance)
  local timer, process, stopped, retry_at, reported, renewed, write_failed

  local function write_roots()
    if not timer then return end
    local roots = {}
    for _, root in ipairs(groups.roots()) do
      local thread = thread_of(root.bufnr)
      if thread then roots[#roots + 1] = { pid = root.pid, thread = thread } end
    end
    local written = write_private(path, vim.json.encode({ roots = roots }))
    if not written and not write_failed then warn('Session processes not shared with the phone: cannot write ' .. path) end
    write_failed = not written
  end

  local function end_lease()
    if timer then
      timer:stop()
      timer:close()
      timer = nil
    end
    if groups then groups.on_roots_changed(nil) end
    vim.uv.fs_unlink(path)
  end

  local function begin_lease(live_ms)
    if not timer then
      timer = vim.uv.new_timer()
      if groups then groups.on_roots_changed(write_roots) end
    end
    timer:start(live_ms, 0, vim.schedule_wrap(function()
      if timer and not timer:is_active() then end_lease() end
    end))
    if groups then write_roots() end
  end

  local function failed(reason)
    retry_at = vim.uv.now() + M.retry_ms
    if reported ~= reason then warn('Live machine data stopped: ' .. reason) end
    reported = reason
  end

  local start

  local function finished(result, output, errors)
    process = nil
    if stopped then return end
    local ok, value = pcall(vim.json.decode, output)
    local status = ok and type(value) == 'table' and value.status
    if result.code ~= 0 or result.signal ~= 0 then
      failed(errors ~= '' and vim.trim(errors) or ('the helper exited with code %d and signal %d'):format(result.code, result.signal))
    elseif status == 'failed' then
      failed(tostring(value.error))
    elseif status == 'ended' then
      reported = nil
      if renewed then start() end
    elseif status ~= 'busy' then
      failed('the helper returned an invalid result')
    end
  end

  start = function()
    renewed = process ~= nil
    if process or (retry_at and vim.uv.now() < retry_at) then return end
    retry_at = nil
    local output, errors = '', ''
    local ok, started = pcall(vim.system, { settings.helper, '--state', settings.state, 'live' }, {
      stdin = true,
      text = true,
      stdout = function(_, data) output = (output .. (data or '')):sub(1, output_limit) end,
      stderr = function(_, data) errors = (errors .. (data or '')):sub(1, output_limit) end,
    }, function(result)
      vim.schedule(function() finished(result, output, errors) end)
    end)
    if ok then process = started else failed('cannot start the helper') end
  end

  local live = {}

  function live.synced(live_ms)
    if stopped or type(live_ms) ~= 'number' or live_ms <= 0 then return end
    begin_lease(math.ceil(live_ms))
    start()
  end

  function live.stop()
    if stopped then return end
    stopped = true
    end_lease()
    local ending = process
    if not ending then return end
    pcall(ending.write, ending, nil)
    vim.defer_fn(function()
      if process == ending then pcall(ending.kill, ending, 15) end
    end, M.stop_ms)
  end

  return live
end

return M
