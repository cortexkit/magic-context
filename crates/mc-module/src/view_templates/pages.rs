use crate::tool_views::{read::Read, ToolView};

// Occipital's evaluator budgets 262,144 Unicode scalars for a rendered tree.
// If an optional section exceeds that budget, show the original tool reply
// instead of silently shortening search excerpts or current item text.
const PAGE_TEXT_SCALARS: usize = 262_144;

pub(super) fn source(tool: ToolView) -> Option<String> {
    let (page, show_output) = match tool {
        ToolView::Reduce | ToolView::Keep => return None,
        ToolView::Expand => (EXPAND.to_owned(), "true"),
        ToolView::Search => (SEARCH.to_owned(), "!showMatches"),
        ToolView::Memory => (
            items(Read::Memories, MEMORY_FACTS),
            "!showItems || missingItems",
        ),
        ToolView::Note => (items(Read::Notes, NOTE_FACTS), "!showItems || missingItems"),
    };
    Some(format!(
        r#"export const textBudget = {PAGE_TEXT_SCALARS}
{page}

{{{show_output} ? (view.output == null
  ? <Hint text="No tool reply is available." />
  : <Fold text={{view.output}} markdown={{false}} />) : null}}
"#,
    ))
}

const EXPAND: &str = r#"
<Facts>
<Fact label="Requested message" value={input.message} />
<Fact label="Requested from" value={input.start} />
<Fact label="Requested to" value={input.end} />
<Fact label="Requested offset" value={input.offset} />
<Fact label="Requested tag" value={Text(view.record.tag ?? view.start.tag ?? "")} />
</Facts>
"#;

const SEARCH: &str = r#"export const failed = view.call.isError == true || view.record.outcome == "error"
export const groups = view.detail.groups ?? []
export const shown = Count(groups)
export const total = view.record.total
export const size = Sum(Each(groups, "group", Len(group.title) + Len(group.subtitle) + Len(group.open) + Sum(Each(group.lines, "line", Len(line.text) + Len(line.how)))))
export const showMatches = !failed && view.call.phase == "answered" && (view.record.shown ?? 0) > 0 && shown > 0 && shown <= 200 && size <= textBudget

{showMatches ? <Matches groups={groups} shown={shown} total={total} /> : null}

{showMatches && view.detail.truncated == true ? <Hint text="Only part of the match detail was kept." /> : null}

{!showMatches && !failed && (view.record.shown ?? 0) > 0 ? <Hint text="Match detail is unavailable. The stored reply is shown when available." /> : null}

{!showMatches ? <Facts>
<Fact label="Requested result limit" value={input.limit} />
</Facts> : null}
"#;

fn items(read: Read, facts: &str) -> String {
    let name = read.declaration().name.expect("named page read");
    format!(
        r#"export const read = view.reads.{name}
export const items = read.value.items ?? []
export const failed = view.call.isError == true || view.record.outcome == "error"
export const size = Sum(Each(items, "item", Len(item.text) + Len(item.id) + Len(item.facts.category) + Len(item.facts.level) + Len(item.facts.status)))
export const showItems = !failed && view.call.phase == "answered" && view.record.readIds != null && read.status == "ready" && Count(items) > 0 && Count(items) <= 50 && size <= textBudget
export const missingItems = Sum(Each(items, "item", item.found == true && item.text != null ? 0 : 1)) > 0

{{showItems ? Each(items, "item", item.found == true && item.text != null
  ? [<Facts>
      <Fact label="Current text for item" value={{Text(item.id)}} />
{facts}    </Facts>, <Fold text={{item.text}} markdown={{false}} />]
  : <Hint text={{"Item " + Text(item.id) + " is not available now."}} />) : null}}

{{!showItems ? <Hint text="Current text is unavailable. The stored reply is shown when available." /> : null}}

{{showItems && missingItems && view.output != null ? <Hint text="Stored tool reply" /> : null}}

{{!showItems ? <Facts>
<Fact label="Requested action" value={{input.action}} />
<Fact label="Requested offset" value={{input.offset}} />
</Facts> : null}}
"#,
    )
}

const MEMORY_FACTS: &str = r#"      <Fact label="Current category" value={Text(item.facts.category ?? "")} />
      <Fact label="Current level" value={Text(item.facts.level ?? "")} />
"#;
const NOTE_FACTS: &str = r#"      <Fact label="Current status" value={Text(item.facts.status ?? "")} />
"#;
