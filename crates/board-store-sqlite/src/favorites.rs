use board_core::{ActorRef, AgentId, InboxEventBody, ItemId, ItemRef, PageRequest};
use board_store::{FavoritesPage, Store, WriteCtx, Written, favorite_owner};
use rusqlite::params;
use std::collections::HashSet;

use crate::{Result, SqliteStore, db, inbox, queries};

impl SqliteStore {
    pub(crate) async fn set_favorite(
        &self,
        ctx: &WriteCtx,
        reference: ItemRef,
        add: bool,
    ) -> Result<Written<()>> {
        let agent = favorite_owner(&ctx.actor)?;
        self.write(ctx, move |mutation| {
            let item = if mutation.admin_grants_only {
                queries::hosted_item(mutation.conn, &reference, agent)?
            } else {
                queries::item(mutation.conn, &reference)?
            };
            let sql = if add {
                "INSERT INTO favorites(agent,item) VALUES(?,?) ON CONFLICT(agent,item) DO NOTHING"
            } else {
                "DELETE FROM favorites WHERE agent=? AND item=?"
            };
            let changed = mutation
                .conn
                .execute(sql, params![agent.to_string(), item.to_string()])
                .map_err(db::error)?;
            if changed != 0 {
                inbox::emit(mutation, agent, InboxEventBody::FavoritesChanged {})?;
            }
            Ok(())
        })
        .await
    }

    pub(crate) async fn favorite_page(
        &self,
        actor: &ActorRef,
        members_only: bool,
        item: Option<ItemId>,
        page: Option<PageRequest>,
    ) -> Result<FavoritesPage> {
        let agent = favorite_owner(actor)?;
        let actor = actor.clone();
        let clock = self.writer_clock.clone();
        let (limit, after) = FavoritesPage::bounds(item, page.as_ref())?;
        let scoped = members_only || self.admin_grants_only();
        self.read_budgeted(move |conn, store, deadline| {
            db::authorize_actor(conn, &actor, clock.now())?;
            let cursor = inbox::head(conn, store, agent)?;
            let predicate = if item.is_some() { "=" } else { ">" };
            let key = item.or(after).map(|id| id.to_string()).unwrap_or_default();
            deadline.check(crate::budget::Step::Keyed, conn)?;
            let items = db::rows(
                conn,
                &format!(
                    "SELECT json_quote(f.item) FROM favorites f JOIN items i ON i.id=f.item \
                     WHERE f.agent=?1 AND f.item{predicate}?2 AND (NOT ?3 OR EXISTS(\
                     SELECT 1 FROM board_members WHERE board_id=i.board_id AND agent_id=?1)) \
                     ORDER BY f.item LIMIT ?4"
                ),
                vec![
                    agent.to_string().into(),
                    key.into(),
                    i64::from(scoped).into(),
                    i64::from(limit + 1).into(),
                ],
            )?;
            Ok(FavoritesPage::from_rows(items, limit, cursor))
        })
        .await
    }
}

pub(crate) fn notify_delete(
    mutation: &mut db::Mutation<'_>,
    items: &HashSet<ItemId>,
) -> Result<()> {
    let agents = db::rows::<AgentId>(
        mutation.conn,
        "SELECT DISTINCT json_quote(f.agent) FROM favorites f JOIN items i ON i.id=f.item \
         WHERE f.item IN (SELECT value FROM json_each(?1)) AND (NOT ?2 OR EXISTS(\
         SELECT 1 FROM board_members WHERE board_id=i.board_id AND agent_id=f.agent)) \
         ORDER BY f.agent",
        vec![
            db::encode(items)?.into(),
            i64::from(mutation.admin_grants_only).into(),
        ],
    )?;
    for agent in agents {
        inbox::emit(mutation, agent, InboxEventBody::FavoritesChanged {})?;
    }
    Ok(())
}
