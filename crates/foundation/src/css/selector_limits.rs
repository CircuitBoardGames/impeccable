//! What a selector may be before the `selectors` library reads and matches it. It calls itself once for each bracket in a bracket and for each
//! combinator, so a selector of some thousand of them ended the process: in a file (impeccable#156) and in a snapshot of a live page
//! (impeccable#158). Both engines ask here.

use cssparser::{ParseError, Parser, ParserInput, Token};
use selectors::parser::{Component, Selector, SelectorImpl};

/// The most brackets that may be open at once. CSS that somebody wrote, or a tool, is far from this. `:is` needs the most stack: on 1 MiB, which
/// is what the main thread has on Windows, a release build overflows between 256 and 512, a debug build at 128 or before.
pub const MAX_NESTING: usize = 64;

/// The most combinators of a selector, those of a selector in it included.
pub const MAX_STEPS: usize = 128;

/// Whether brackets in `text` are nested deeper than [`MAX_NESTING`], as cssparser reads them, which is what reads the selectors.
pub fn too_deep(text: &str) -> bool {
    fn deeper_than(limit: usize, parser: &mut Parser<'_, '_>) -> bool {
        loop {
            match parser.next() {
                Ok(Token::Function(_) | Token::ParenthesisBlock | Token::SquareBracketBlock | Token::CurlyBracketBlock) => {}
                Ok(_) => continue,
                Err(_) => return false,
            }
            let mut deep = limit == 0;
            if !deep {
                // An error is what is left of the block after the answer.
                let _ = parser.parse_nested_block(|inner| {
                    deep = deeper_than(limit - 1, inner);
                    Ok::<(), ParseError<'_, ()>>(())
                });
            }
            if deep {
                return true;
            }
        }
    }
    // Most selectors have so few that there is nothing to look at.
    text.matches(['(', '[', '{']).count() > MAX_NESTING && deeper_than(MAX_NESTING, &mut Parser::new(&mut ParserInput::new(text)))
}

/// The most combinators that a selector of the list has in a row, with those of a selector in it (`:is`, `:not`, `:has` and the like).
pub fn steps<Impl: SelectorImpl>(list: &[Selector<Impl>]) -> usize {
    let of = |selector: &Selector<Impl>| {
        let (mut own, mut inner) = (0, 0);
        for component in selector.iter_raw_match_order() {
            inner = inner.max(match component {
                Component::Combinator(_) => {
                    own += 1;
                    0
                }
                Component::Is(list) | Component::Where(list) | Component::Negation(list) => steps(list.slice()),
                Component::NthOf(data) => steps(data.selectors()),
                Component::Slotted(one) | Component::Host(Some(one)) => steps(std::slice::from_ref(one)),
                Component::Has(list) => list.iter().map(|relative| steps(std::slice::from_ref(&relative.selector))).max().unwrap_or(0),
                _ => 0,
            });
        }
        own + inner
    };
    list.iter().map(of).max().unwrap_or(0)
}
