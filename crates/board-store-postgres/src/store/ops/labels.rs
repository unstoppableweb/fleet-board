use board_core::{
    Board, BoardId, Color, ConflictReason, EventBody, Label, LabelAppliesTo, LabelId, LabelRef,
    Page, PageRequest, StoreId,
    input::{LabelPatch, NewLabel},
};
use board_store::StoreError;

use super::{Conn, Mutation, Result, member, page, token};
use crate::store::db::{col, deferred, encode, enum_text, head, integer, invalid};

pub(in crate::store) fn resolve_label(
    c: &mut Conn<'_, '_>,
    board: BoardId,
    reference: &LabelRef,
) -> Result<LabelId> {
    let (column, value) = match reference {
        LabelRef::Id(id) => ("id", id.to_string()),
        LabelRef::Name(name) => ("name_fold", name.fold()),
    };
    let row = c.opt(
        &format!("SELECT id FROM @.labels WHERE board_id=$1 AND {column}=$2"),
        &[&board.to_string(), &value],
    )?;
    col::<&str>(
        &row.ok_or(StoreError::NotFound {
            what: "label; run board label create",
        })?,
        0,
    )?
    .parse()
    .map_err(invalid)
}

pub(in crate::store) fn list_labels(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    board: BoardId,
    request: &PageRequest,
) -> Result<Page<Label>> {
    let _: Board = c.data("boards", board, "board")?;
    let (name, id): (String, String) = token(request)?.unwrap_or_default();
    let labels = c.datas(
        "SELECT data FROM @.labels WHERE board_id=$1 AND (name_fold,id)>($2,$3) ORDER BY name_fold,id LIMIT $4",
        &[&board.to_string(), &name, &id, &i64::from(request.limit + 1)],
    )?;
    page(labels, request, head(c, store)?, |label: &Label| {
        (label.name.fold(), label.id.to_string())
    })
}

fn check_group(
    c: &mut Conn<'_, '_>,
    board: BoardId,
    id: Option<LabelId>,
    group: Option<LabelId>,
) -> Result<()> {
    if let Some(group) = group {
        let parent: Label = c.data("labels", group, "label group")?;
        if parent.board_id != board || parent.group.is_some() || Some(group) == id {
            return Err(invalid(
                "label groups must be on the same board and one level deep",
            ));
        }
        if let Some(id) = id
            && c.flag(
                "SELECT EXISTS(SELECT 1 FROM @.labels WHERE group_id=$1)",
                &[&id.to_string()],
            )?
        {
            return Err(invalid("a label group cannot itself join a group"));
        }
    }
    Ok(())
}

fn save_label(c: &mut Conn<'_, '_>, label: &Label) -> Result<()> {
    let id = label.id.to_string();
    let board = label.board_id.to_string();
    let folded = label.name.fold();
    if c.flag(
        "SELECT EXISTS(SELECT 1 FROM @.labels WHERE board_id=$1 AND name_fold=$2 AND id<>$3)",
        &[&board, &folded, &id],
    )? {
        return Err(StoreError::Conflict(ConflictReason::NameTaken));
    }
    let count = c.exec(
        "INSERT INTO @.labels(id,board_id,name,name_fold,color,description,group_id,applies_to,version,created_by,created_at,updated_at,data) \
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13) ON CONFLICT(id) DO UPDATE SET name=excluded.name, \
         name_fold=excluded.name_fold,color=excluded.color,description=excluded.description,group_id=excluded.group_id, \
         applies_to=excluded.applies_to,version=excluded.version,updated_at=excluded.updated_at,data=excluded.data",
        &[&id, &board, &label.name.as_str(), &folded, &label.color.as_ref().map(Color::as_str), &label.description,
          &label.group.map(|group| group.to_string()), &enum_text(&label.applies_to)?, &integer(label.version)?,
          &label.created_by.id.to_string(), &label.created_at.0, &label.updated_at.0, &encode(label)?],
    )?;
    if count != 1 {
        return Err(StoreError::Internal("the label row did not change".into()));
    }
    Ok(())
}

pub(in crate::store) fn create_label(
    m: &mut Mutation<'_, '_>,
    (board, new): (BoardId, NewLabel),
) -> Result<Label> {
    member(m, board)?;
    new.validate().map_err(invalid)?;
    let count: i64 = col(
        &m.c.row(
            "SELECT count(*) FROM @.labels WHERE board_id=$1",
            &[&board.to_string()],
        )?,
        0,
    )?;
    if count >= 500 {
        return Err(invalid("at most 500 labels per board"));
    }
    check_group(&mut m.c, board, None, new.group)?;
    let label = Label {
        id: LabelId::new(),
        board_id: board,
        name: new.name,
        color: new.color,
        description: new.description,
        group: new.group,
        applies_to: new.applies_to,
        version: 1,
        created_by: m
            .ctx
            .actor
            .as_agent()
            .cloned()
            .ok_or(StoreError::Unauthorized)?,
        created_at: m.ctx.now,
        updated_at: m.ctx.now,
    };
    save_label(&mut m.c, &label)?;
    m.emit(
        Some(board),
        EventBody::LabelCreated {
            label: label.clone(),
        },
    )?;
    Ok(label)
}

pub(in crate::store) fn update_label(
    m: &mut Mutation<'_, '_>,
    (id, patch): (LabelId, LabelPatch),
) -> Result<Label> {
    patch.validate().map_err(invalid)?;
    let mut label: Label = m.c.data("labels", id, "label")?;
    member(m, label.board_id)?;
    let old = label.clone();
    if let Some(value) = patch.name {
        label.name = value;
    }
    if let Some(value) = patch.color {
        label.color = value;
    }
    if let Some(value) = patch.description {
        label.description = value;
    }
    if let Some(value) = patch.group {
        label.group = value;
    }
    if let Some(value) = patch.applies_to {
        label.applies_to = value;
    }
    check_group(&mut m.c, label.board_id, Some(id), label.group)?;
    if label.applies_to != old.applies_to && label.applies_to != LabelAppliesTo::Any && m.c.flag(
        "SELECT EXISTS(SELECT 1 FROM @.item_labels l JOIN @.items i ON i.id=l.item_id WHERE l.label_id=$1 AND i.kind<>$2)",
        &[&id.to_string(), &enum_text(&label.applies_to)?],
    )? {
        return Err(invalid("label is applied to incompatible items"));
    }
    if label.group != old.group && let Some(group) = label.group && m.c.flag(
        "SELECT EXISTS(SELECT 1 FROM @.item_labels a JOIN @.item_labels b ON a.item_id=b.item_id \
         JOIN @.labels l ON l.id=b.label_id WHERE a.label_id=$1 AND l.group_id=$2 AND l.id<>$1)",
        &[&id.to_string(), &group.to_string()],
    )? {
        return Err(invalid("group change would violate exclusive item labels"));
    }
    if label != old {
        save_update(m, &mut label)?;
    }
    Ok(label)
}

fn save_update(m: &mut Mutation<'_, '_>, label: &mut Label) -> Result<()> {
    label.version += 1;
    label.updated_at = m.ctx.now;
    save_label(&mut m.c, label)?;
    m.emit(
        Some(label.board_id),
        EventBody::LabelUpdated {
            label: label.clone(),
        },
    )
}

pub(in crate::store) fn delete_label(m: &mut Mutation<'_, '_>, id: LabelId) -> Result<()> {
    let label: Label = m.c.data("labels", id, "label")?;
    member(m, label.board_id)?;
    let id_text = id.to_string();
    if m.c.flag(
        "SELECT EXISTS(SELECT 1 FROM @.item_labels WHERE label_id=$1)",
        &[&id_text],
    )? {
        return Err(deferred("remove label from items"));
    }
    let children: Vec<Label> = m.c.datas(
        "SELECT data FROM @.labels WHERE group_id=$1 ORDER BY id",
        &[&id_text],
    )?;
    for mut child in children {
        child.group = None;
        save_update(m, &mut child)?;
    }
    m.c.exec("DELETE FROM @.labels WHERE id=$1", &[&id_text])?;
    m.emit(
        Some(label.board_id),
        EventBody::LabelDeleted { label_id: id },
    )
}
