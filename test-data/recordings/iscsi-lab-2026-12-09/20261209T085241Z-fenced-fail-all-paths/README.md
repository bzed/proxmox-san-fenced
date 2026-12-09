# pve-san-replay export

Anonymized recording of a `pve-san-fenced` run, ready to be published
into `test-data/`. Every record passed through the shared anonymizer
and the leak check passed.

Header record (anonymized), stored in `segment-2026-12-09T08:52:41.528Z.jsonl`:

```json
{
  "format": 1,
  "daemon_version": "0.REV01",
  "host": "pve001",
  "options": {
    "poll_interval_ms": 5000,
    "max_failures": 6,
    "kill_margin_ms": 5000,
    "kill_timeout_ms": 30000
  },
  "sysrq_chars": "s,b",
  "test_mode": false,
  "start_wall": "2026-12-09T08:52:41.528Z"
}
```
