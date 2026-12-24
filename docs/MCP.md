# MCP

Turn on **Settings → Enable MCP**. Use the full path to `GPTSwap.exe` as a stdio command. It takes no arguments.

```powershell
claude mcp add --transport stdio --scope user gptswap -- "C:\Tools\GPTSwap\GPTSwap.exe"
```

| Tool | Use |
| --- | --- |
| `list_accounts` | List saved accounts, status, and limits. |
| `acquire_account` | Reserve Desktop and choose an account with enough quota. |
| `select_account` | Reserve Desktop for the exact `account_id`. |
| `get_status` | Check Desktop and the reservation. |
| `refresh_limits` | Update limits in the background. |
| `renew_lease` | Extend a reservation. |
| `release_account` | Free Desktop for the next task. |

Save the returned `lease_id`. Wait for `ready` before starting work. Release the reservation when done. The default is 30 minutes.

If a switch fails, `get_status` can show the component and step in `error_detail`.

`list_accounts` includes the `disabled` flag. Disabled accounts are skipped in selection and refresh until enabled in GPTSwap.

GPTSwap closes its MCP connections during an app update. Reconnect GPTSwap in your client after the restart if needed.
