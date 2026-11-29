use super::*;

// Only the live database may establish that an old reporting credential
// belonged to a current node. Names, numeric ids and addresses are reusable.
fn identity(live: &Connection, old: &str) -> Result<Option<(i64, String)>> {
    Ok(live
        .query_row(
            "SELECT id,token FROM node WHERE token=?1 OR id=(
        SELECT node FROM report_token_history WHERE digest=?2)",
            params![old, crate::auth::sha256(old)],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}
fn established(live: &Connection) -> Result<bool> {
    Ok(live.query_row("SELECT EXISTS(SELECT 1 FROM node) OR EXISTS(SELECT 1 FROM setting WHERE key='report_identity_established')",[],|r|r.get(0))?)
}
fn rows(candidate: &Connection) -> Result<Vec<(i64, String)>> {
    let mut q = candidate.prepare("SELECT id,token FROM node ORDER BY id")?;
    let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}
pub(super) fn reconcile(live: &Connection, candidate: &Connection) -> Result<()> {
    if !established(live)? {
        return Ok(());
    }
    candidate.execute("DELETE FROM report_token_history", [])?;
    candidate.execute("INSERT OR REPLACE INTO setting VALUES('report_identity_established','1')", [])?;
    let mut matched = HashSet::new();
    for (id, old) in rows(candidate)? {
        if let Some((current, token)) = identity(live, &old)? {
            anyhow::ensure!(matched.insert(current), "backup maps two nodes to the same reporting identity");
            candidate.execute("UPDATE node SET token=? WHERE id=?", params![token, id])?;
            let mut q = live.prepare("SELECT digest FROM report_token_history WHERE node=?")?;
            for digest in q.query_map([current], |r| r.get::<_, String>(0))? {
                candidate.execute("INSERT INTO report_token_history VALUES(?,?)", params![digest?, id])?;
            }
            if crate::maintenance::offline(live, current)? {
                candidate.execute(
                    "INSERT INTO node_maintenance(node,offline_only) VALUES(?,1)
                    ON CONFLICT(node) DO UPDATE SET offline_only=1,key_hash=NULL",
                    [id],
                )?;
            }
        } else {
            candidate
                .execute("UPDATE node SET token=? WHERE id=?", params![crate::auth::random_token(), id])?;
        }
    }
    Ok(())
}

impl Db {
    pub fn restore_unmatched(&self, path: &str) -> Result<Vec<i64>> {
        let candidate = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        candidate.execute_batch("PRAGMA trusted_schema=OFF")?;
        let plain:bool=candidate.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='node' AND sql NOT LIKE 'CREATE VIRTUAL%')",[],|r|r.get(0))?;
        anyhow::ensure!(plain, "invalid node table");
        let nodes = rows(&candidate)?;
        let live = self.conn();
        let mut unmatched = Vec::new();
        if established(&live)? {
            for (id, token) in nodes {
                if identity(&live, &token)?.is_none() {
                    unmatched.push(id);
                }
            }
        }
        Ok(unmatched)
    }
}
