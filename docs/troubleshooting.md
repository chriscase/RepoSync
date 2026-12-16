# Troubleshooting

## Common Issues

### Daemon won't start

**Symptom**: `systemctl start reposync` fails

**Check logs**:
```bash
journalctl -u reposync -n 50 --no-pager
```

**Common causes**:
- Config file not found → verify path in service file
- Missing environment variables → check `/etc/reposync/env`
- Port already in use → check `ss -tlnp | grep 8080`
- Database permissions → verify `reposync` user owns data directory

### SVN authentication failure

**Symptom**: Logs show "SVN authentication failed"

**Debug**:
```bash
# Test SVN credentials manually
svn info --username sync-service --password "$REPOSYNC_SVN_PASSWORD" https://svn.company.com/repos/project
```

**Common causes**:
- Wrong password in env file
- SVN URL incorrect (check for trailing slash)
- Network/firewall blocking access to SVN server

### GitHub authentication failure

**Symptom**: Logs show "GitHub API returned 401"

**Debug**:
```bash
# Test GitHub token manually
curl -H "Authorization: token $REPOSYNC_GITHUB_TOKEN" https://api.github.com/user
# For GHE:
curl -H "Authorization: token $REPOSYNC_GITHUB_TOKEN" https://github.company.com/api/v3/user
```

**Common causes**:
- Token expired or revoked
- Token missing `repo` scope
- Wrong API URL (GitHub.com vs GHE)

### Author mapping not working

**Symptom**: Commits appear as wrong author or as the sync service account

**Debug**:
```bash
reposync identity list
```

**Common causes**:
- User not in authors.toml → add the mapping
- SVN pre-revprop-change hook not enabled → see getting-started.md
- Typo in SVN username in mapping file

### Commits not syncing

**Symptom**: Changes made on one side don't appear on the other

**Check sync status**:
```bash
reposync status
reposync audit --limit 10
```

**Common causes**:
- Daemon not running → `systemctl status reposync`
- Sync is paused due to unresolved conflict → `reposync conflicts list`
- Webhook not configured (relying on polling) → check poll interval
- Suspected echo → compare the exact final trailer and, for Git, the applied pair/revision/SHA in `sync_records`. See [Echo Suppression](architecture.md#echo-suppression).

### Team poll reports an incomplete SVN log

The engine checks two verbose reads of the same fixed revision range before applying anything. Missing `msg` (not an explicitly empty message), missing `paths`, malformed XML, or different revision lists or path counts hold the whole range. The poll returns a transient error and retries next cycle without advancing the SVN cursor. A failed SVN command retains its own classification, including permanent authentication and access errors.

Look for **incomplete SVN log** once per pair and revision per daemon process. It shows the pair name, revision (range start if unknown), reason, path counts when available and up to 4 KiB of XML with URL userinfo stripped. Treat excerpts as private: they may still contain paths, authors or log text. Repeated errors after that warning can mean the account sees only part of the revision, or that its message property is absent. Verify visibility and repository health with an administrator; don't move the cursor past it. Two similarly incomplete replies with all required fields and equal path counts cannot reliably be detected.

Before replaying old history, verify that applied receipts still exist. Retention can remove them; an old Git copy without its receipt will not be suppressed by its trailer alone. Do not infer that all such commits are safe to replay.

### Webhook not received

**Symptom**: Changes sync only on poll interval, not immediately

**Debug**:
- Verify webhook is configured in GitHub repo settings
- Check webhook delivery log in GitHub (Settings → Webhooks → Recent Deliveries)
- Verify daemon is accessible from GitHub (firewall, DNS)
- Check webhook secret matches

### Database corruption

**Symptom**: "database disk image is malformed" error

**Recovery**:
```bash
# Stop daemon
sudo systemctl stop reposync

# Attempt recovery
sqlite3 /var/lib/reposync/reposync.db ".recover" | sqlite3 /var/lib/reposync/reposync-recovered.db

# Replace and restart
mv /var/lib/reposync/reposync.db /var/lib/reposync/reposync.db.corrupt
mv /var/lib/reposync/reposync-recovered.db /var/lib/reposync/reposync.db
sudo systemctl start reposync
```

## Getting Help

- Check logs: `journalctl -u reposync -f` or `docker logs reposync`
- CLI diagnostics: `reposync status` and `reposync validate --config /etc/reposync/config.toml`
- File an issue: https://github.com/chriscase/RepoSync/issues
