-- One shortcut for the Rex overview. ACA owns selection, creation, history and navigation.
local home = os.getenv("HOME")
local root = home .. "/.local/share/aca-rex/bin"
local aca = os.getenv("ACA_REX_BIN") or (root .. "/aca")

local function server()
  local status = assert(rex.call("server.status"))
  for _, listener in ipairs(status.listeners or {}) do
    if listener.primary and listener.transport == "unix" then return listener.endpoint end
  end
  error("ACA needs a local Rex socket", 0)
end

local function overview(ctx)
  if not ctx.block_id or not ctx.client_id or (ctx.origin ~= "key" and ctx.origin ~= "palette") then
    error("Use Ctrl+Q in a Rex terminal.", 0)
  end
  local proc = rex.call("block.method", { session_id = ctx.session_id, block_id = ctx.block_id, method = "process" })
  if ctx.origin == "key" and proc and proc.foreground and proc.foreground.name == "tmux" then
    rex.call("block.method", { session_id = ctx.session_id, block_id = ctx.block_id,
      method = "write", args = { data = string.char(17) } })
    return
  end
  local cmd = { aca, "rex", "tui", "--from", ctx.block_id, "--client", ctx.client_id }
  local result, err = rex.exec(cmd, {
    timeout = 12,
    env = {
      REX_SERVER = server(), ACA_BACKEND = "rex",
      ACA_REX_BROWSER = root .. "/chrome", ACA_LOGIN_BROWSER_APP = "Google Chrome",
      PATH = home .. "/.local/bin:/opt/homebrew/bin:/usr/local/bin:" .. (os.getenv("PATH") or "/usr/bin:/bin"),
    }
  })
  if not result or not result.ok then
    local reason = result and result.stderr or tostring(err)
    rex.ui.pick {title = "ACA · " .. reason, items = {}, timeout = 10}
    return
  end
  local to = rex.json.decode(result.stdout)
  if to.pane == ctx.block_id then return end
  -- Show only on the pressing client. Don't send Ctrl+Q to the underlying program.
  local _, attach_err = rex.call("session.attach", { session_id = to.session, event_scope = "session" })
  if attach_err then error(tostring(attach_err), 0) end
  local _, why = rex.call("session.focus_block", { session_id = to.session, block_id = to.pane })
  if why then error(tostring(why), 0) end
  rex.client.queue("session.select", { session_id = to.session, window_id = to.window })
end

rex.action{
  name = "aca_home",
  title = "打开或返回 ACA 总览",
  category = "ACA",
  args = {},
  run = overview,
}
rex.bind("ctrl+q", "aca_home")
