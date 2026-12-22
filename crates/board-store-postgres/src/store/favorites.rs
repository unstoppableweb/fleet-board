use board_core::{ActorRef, AgentId, InboxEventBody, ItemId, ItemRef, PageRequest};
use board_store::{FavoritesPage, favorite_owner};
use std::time::Duration;

use super::{Mutation, PgStore, Result, db, inbox, ops::items};

pub(super) fn set(
    mutation: &mut Mutation<'_, '_>,
    (agent, reference, add): (AgentId, ItemRef, bool),
) -> Result<()> {
    let item = if mutation.admin_grants_only {
        items::member_item(&mut mutation.c, &reference, agent)?
    } else {
        items::resolve_item(&mut mutation.c, &reference, None)?
    };
    let sql = if add {
        "INSERT INTO @.favorites(agent,item) VALUES($1,$2) ON CONFLICT(agent,item) DO NOTHING"
    } else {
        "DELETE FROM @.favorites WHERE agent=$1 AND item=$2"
    };
    let changed = mutation
        .c
        .exec(sql, &[&agent.to_string(), &item.to_string()])?;
    if changed != 0 {
        inbox::emit(mutation, agent, InboxEventBody::FavoritesChanged {})?;
    }
    Ok(())
}

pub(super) fn notify_delete(mutation: &mut Mutation<'_, '_>, items: &[String]) -> Result<()> {
    let rows = mutation.c.rows(
        "SELECT DISTINCT f.agent FROM @.favorites f JOIN @.items i ON i.id=f.item \
         WHERE f.item=ANY($1) AND (NOT $2 OR EXISTS(SELECT 1 FROM @.board_members \
         WHERE board_id=i.board_id AND agent_id=f.agent)) ORDER BY f.agent",
        &[&items, &mutation.admin_grants_only],
    )?;
    for row in rows {
        let agent = db::col::<&str>(&row, 0)?.parse().map_err(db::invalid)?;
        inbox::emit(mutation, agent, InboxEventBody::FavoritesChanged {})?;
    }
    Ok(())
}

impl PgStore {
    pub(super) async fn favorite_page(
        &self,
        actor: &ActorRef,
        members_only: bool,
        item: Option<ItemId>,
        page: Option<PageRequest>,
    ) -> Result<FavoritesPage> {
        let agent = favorite_owner(actor)?;
        let actor = actor.clone();
        let (limit, after) = FavoritesPage::bounds(item, page.as_ref())?;
        let scoped = members_only || self.grants_only();
        let budget = Duration::from_millis(board_core::limits::QUERY_PAGE_BUDGET_MS);
        self.lease(Some(budget), move |conn, store| {
            db::authorize_reader(conn, &actor)?;
            let cursor = inbox::head(conn, store, agent)?;
            let predicate = if item.is_some() { "=" } else { ">" };
            let key = item.or(after).map(|id| id.to_string()).unwrap_or_default();
            let rows = conn.rows(
                &format!(
                    "SELECT f.item FROM @.favorites f JOIN @.items i ON i.id=f.item \
                     WHERE f.agent=$1 AND f.item{predicate}$2 AND (NOT $3 OR EXISTS(\
                     SELECT 1 FROM @.board_members WHERE board_id=i.board_id AND agent_id=$1)) \
                     ORDER BY f.item LIMIT $4"
                ),
                &[&agent.to_string(), &key, &scoped, &i64::from(limit + 1)],
            )?;
            let items = rows
                .iter()
                .map(|row| db::col::<&str>(row, 0)?.parse().map_err(db::invalid))
                .collect::<Result<_>>()?;
            Ok(FavoritesPage::from_rows(items, limit, cursor))
        })
        .await
    }
}
