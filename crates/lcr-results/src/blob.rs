//! Lo poco de Azure Blob Storage que usa el SDK de las acciones para subir: el cuerpo XML de
//! `Put Block List`.

/// Un bloque de la lista, con el id tal como viene (base64 del SDK).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockRef {
    /// De un blob ya confirmado antes. Aquí nunca se guardan, así que pedirlo es un error.
    Committed(String),
    Uncommitted(String),
    /// El más reciente con ese id, confirmado o no: el que usa siempre el SDK.
    Latest(String),
}

impl BlockRef {
    pub fn id(&self) -> &str {
        match self {
            BlockRef::Committed(id) | BlockRef::Uncommitted(id) | BlockRef::Latest(id) => id,
        }
    }
}

/// Lee `<BlockList><Latest>id</Latest>…</BlockList>`. Un lector a mano basta: el formato es
/// plano y los ids son base64, sin nada que escapar más allá de las entidades básicas.
pub fn parse_block_list(xml: &str) -> Result<Vec<BlockRef>, String> {
    let body = xml.trim_start_matches('\u{feff}').trim();
    let body = match body.strip_prefix("<?xml") {
        Some(rest) => rest
            .split_once("?>")
            .map(|(_, rest)| rest.trim())
            .ok_or("the XML declaration is not closed")?,
        None => body,
    };
    let inner = body
        .strip_prefix("<BlockList>")
        .and_then(|rest| rest.strip_suffix("</BlockList>"))
        .ok_or("expected a <BlockList> element")?;
    let mut blocks = Vec::new();
    let mut rest = inner.trim();
    while !rest.is_empty() {
        let after_open = rest
            .strip_prefix('<')
            .ok_or_else(|| format!("unexpected text `{}`", preview(rest)))?;
        let (tag, after_tag) = after_open
            .split_once('>')
            .ok_or("an element is not closed")?;
        let close = format!("</{tag}>");
        let (value, after_value) = after_tag
            .split_once(close.as_str())
            .ok_or_else(|| format!("<{tag}> is not closed"))?;
        let id = unescape(value.trim());
        if id.is_empty() {
            return Err(format!("<{tag}> has an empty block id"));
        }
        blocks.push(match tag {
            "Committed" => BlockRef::Committed(id),
            "Uncommitted" => BlockRef::Uncommitted(id),
            "Latest" => BlockRef::Latest(id),
            other => return Err(format!("unknown element <{other}>")),
        });
        rest = after_value.trim();
    }
    Ok(blocks)
}

fn preview(text: &str) -> String {
    text.chars().take(20).collect()
}

fn unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_list_the_azure_sdk_sends() {
        let xml = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
                   <BlockList><Latest>AAAA</Latest><Latest>AAAB</Latest>\
                   <Uncommitted>QUJD</Uncommitted><Committed>eHl6</Committed></BlockList>";
        assert_eq!(
            parse_block_list(xml),
            Ok(vec![
                BlockRef::Latest("AAAA".to_owned()),
                BlockRef::Latest("AAAB".to_owned()),
                BlockRef::Uncommitted("QUJD".to_owned()),
                BlockRef::Committed("eHl6".to_owned()),
            ])
        );
        assert_eq!(
            parse_block_list("<BlockList>\n  <Latest> a&amp;b </Latest>\n</BlockList>"),
            Ok(vec![BlockRef::Latest("a&b".to_owned())])
        );
        assert_eq!(parse_block_list("<BlockList></BlockList>"), Ok(Vec::new()));
    }

    #[test]
    fn rejects_what_is_not_a_block_list() {
        assert!(parse_block_list("<Other/>").is_err());
        assert!(parse_block_list("<BlockList><Latest>a</BlockList>").is_err());
        assert!(parse_block_list("<BlockList><Block>a</Block></BlockList>").is_err());
        assert!(parse_block_list("<BlockList><Latest></Latest></BlockList>").is_err());
        assert!(parse_block_list("<BlockList>text</BlockList>").is_err());
    }
}
