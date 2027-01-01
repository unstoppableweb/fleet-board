use std::{
    io::{self, IsTerminal as _, Read as _, Write},
    path::PathBuf,
};

use anyhow::{Context as _, Result};
use board_client::{Client, WikiWriteTarget};
use board_core::{BoardId, BoardRef, PageToken, WikiPath, limits};
use board_protocol::{ApiError, wiki::WikiListQuery};

use crate::{
    App, GetBoardMethod, GetBoardParams,
    args::Wiki,
    output::{safe_block, safe_json, safe_text},
};

pub(crate) async fn run(app: &App, command: Wiki) -> Result<u8> {
    let board = app.board()?;
    let client = app.authenticated().await.context("connect")?;
    let stdout = io::stdout();
    let terminal = stdout.is_terminal();
    let written = match command {
        Wiki::List { page } => {
            let board = resolve_board(&client, board).await?;
            let list = client
                .list_wiki(WikiListQuery {
                    board,
                    limit: page.limit,
                    after: page.after.map(PageToken),
                })
                .await
                .map_err(|error| crate::read_reply_error("wiki", error))?;
            if app.json {
                println!("{}", render_json(&list, terminal)?);
            } else {
                for page in list.items {
                    println!(
                        "{}\t{}\t{}",
                        page.id,
                        page.revision,
                        safe_text(page.path.as_str())
                    );
                }
                if let Some(next) = list.next {
                    println!("Next page: {}", safe_text(&next.0));
                }
            }
            return Ok(0);
        }
        Wiki::Read { path } => {
            let board = resolve_board(&client, board).await?;
            let page = client
                .read_wiki(board, &WikiPath::parse(&path)?)
                .await
                .map_err(|error| crate::read_reply_error("wiki", error))?;
            if app.json {
                println!("{}", render_json(&page, terminal)?);
            } else {
                crate::check_stdout(write_markdown(&mut stdout.lock(), &page.markdown, terminal))?;
            }
            return Ok(0);
        }
        Wiki::Create { path, file } => {
            let path = WikiPath::parse(&path)?;
            let markdown = read_markdown(&client, file).await?;
            let board = resolve_board(&client, board).await?;
            client
                .write_wiki(board, WikiWriteTarget::Create(&path), markdown)
                .await?
        }
        Wiki::Update {
            page_id,
            expected_revision,
            file,
        } => {
            let markdown = read_markdown(&client, file).await?;
            let board = resolve_board(&client, board).await?;
            client
                .write_wiki(
                    board,
                    WikiWriteTarget::Replace(page_id, expected_revision),
                    markdown,
                )
                .await?
        }
        Wiki::Append {
            path,
            expected_revision,
            file,
        } => {
            let path = WikiPath::parse(&path)?;
            let markdown = read_markdown(&client, file).await?;
            let board = resolve_board(&client, board).await?;
            let page = client
                .read_wiki(board, &path)
                .await
                .map_err(|error| crate::read_reply_error("wiki", error))?;
            client
                .write_wiki(
                    board,
                    WikiWriteTarget::Append(page.head.id, expected_revision),
                    markdown,
                )
                .await?
        }
    };
    if app.json {
        println!("{}", render_json(&written, terminal)?);
    } else {
        let replayed = if written.replayed { " (replayed)" } else { "" };
        println!("{} at revision {}{replayed}", written.id, written.revision);
    }
    Ok(0)
}

async fn resolve_board(client: &Client, board: BoardRef) -> Result<BoardId> {
    match board {
        BoardRef::Id(id) => Ok(id),
        board @ BoardRef::Slug(_) => Ok(client
            .call::<GetBoardMethod>(GetBoardParams { board })
            .await?
            .board
            .id),
    }
}

fn write_markdown(out: &mut impl Write, markdown: &str, terminal: bool) -> io::Result<()> {
    if terminal {
        let ending = if markdown.ends_with('\n') { "\n" } else { "" };
        write!(out, "{}{ending}", safe_block(markdown, ""))
    } else {
        out.write_all(markdown.as_bytes())
    }
}

fn render_json(value: &impl serde::Serialize, terminal: bool) -> serde_json::Result<String> {
    let json = serde_json::to_string(value)?;
    Ok(if terminal { safe_json(&json) } else { json })
}

async fn read_markdown(client: &Client, file: PathBuf) -> Result<String> {
    let limit = client
        .welcome()
        .manifest
        .limits
        .and_then(|limits| limits.wiki_max_page_bytes)
        .unwrap_or(limits::DEFAULT_WIKI_PAGE_BYTES)
        .min(limits::MAX_WIKI_PAGE_BYTES);
    let bytes = tokio::task::spawn_blocking(move || {
        let mut bytes = Vec::new();
        if file.as_os_str() == "-" {
            io::stdin().lock().take(limit + 1).read_to_end(&mut bytes)?;
        } else {
            std::fs::File::open(file)?
                .take(limit + 1)
                .read_to_end(&mut bytes)?;
        }
        Ok::<_, io::Error>(bytes)
    })
    .await
    .context("read wiki input task")?
    .map_err(|_| ApiError::invalid_request("could not read wiki input"))?;
    if u64::try_from(bytes.len()).map_or(true, |len| len > limit) {
        return Err(ApiError::invalid_request(format!("wiki input exceeds {limit} bytes")).into());
    }
    String::from_utf8(bytes)
        .map_err(|_| ApiError::invalid_request("wiki input must be UTF-8").into())
}

#[cfg(test)]
mod tests {
    use super::{render_json, write_markdown};

    #[test]
    fn terminal_wiki_markdown_escapes_controls_and_preserves_lines() {
        let mut rendered = Vec::new();
        write_markdown(&mut rendered, "safe\ttext\r\nnext\n", true).unwrap();
        assert_eq!(rendered, b"safe\\ttext\nnext\n");
    }

    #[test]
    fn wiki_json_escapes_direction_controls_only_on_a_terminal() {
        let value = "before\u{202e}after";
        assert_eq!(render_json(&value, true).unwrap(), r#""before\u202eafter""#);
        assert_eq!(render_json(&value, false).unwrap(), format!("\"{value}\""));
    }
}
