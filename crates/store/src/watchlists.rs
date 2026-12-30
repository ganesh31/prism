//! Watchlists: all of them are read and saved together, with a revision that
//! goes up on each save, so a save never undoes one it has not seen.

use crate::{Store, StoreResult, code, parse};
use prism_core::InstrumentKey;
use rusqlite::{Transaction, params};

/// Most symbols in one list.
pub const MAX_SYMBOLS: usize = 50;
/// Longest name, in characters.
pub const MAX_NAME: usize = 40;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Watchlist {
    /// `None` for one not saved yet.
    pub id: Option<i64>,
    pub name: String,
    pub symbols: Vec<InstrumentKey>,
}

/// All lists, in their order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Watchlists {
    pub revision: u64,
    pub lists: Vec<Watchlist>,
}

/// A list Prism makes itself, once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Starter {
    Futures,
    Nifty50,
}

impl Starter {
    fn column(self) -> &'static str {
        match self {
            Self::Futures => "futures",
            Self::Nifty50 => "nifty50",
        }
    }
}

/// How a save ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Saved {
    Yes(Watchlists),
    /// The lists have changed since the revision given.
    Changed,
    Refused(String),
}

/// Tidies the lists, or says what is wrong with them.
fn check(lists: &mut [Watchlist]) -> Result<(), String> {
    let mut names = Vec::new();
    for list in lists {
        list.name = list.name.trim().to_owned();
        let name = &list.name;
        if name.is_empty() {
            return Err("a watchlist needs a name".into());
        }
        if name.chars().count() > MAX_NAME {
            return Err(format!(
                "a watchlist's name can have {MAX_NAME} characters at most"
            ));
        }
        let folded = name.to_lowercase();
        if names.contains(&folded) {
            return Err(format!("there are two watchlists named {name:?}"));
        }
        names.push(folded);
        if list.symbols.len() > MAX_SYMBOLS {
            return Err(format!(
                "a watchlist can hold {MAX_SYMBOLS} symbols; {name:?} has {}",
                list.symbols.len()
            ));
        }
        for (i, key) in list.symbols.iter_mut().enumerate() {
            key.symbol = key.symbol.trim().to_uppercase();
            if key.symbol.is_empty() {
                return Err(format!("symbol {} of {name:?} is empty", i + 1));
            }
        }
        for (i, key) in list.symbols.iter().enumerate() {
            if list.symbols[..i].contains(key) {
                return Err(format!("{key} is in {name:?} twice"));
            }
        }
    }
    Ok(())
}

fn read(tx: &Transaction<'_>) -> StoreResult<Watchlists> {
    let revision: i64 = tx.query_row("SELECT revision FROM watchlists_state", [], |r| r.get(0))?;
    let revision = revision.unsigned_abs();
    let mut lists = tx
        .prepare("SELECT id, name FROM watchlists ORDER BY position")?
        .query_map([], |r| {
            Ok(Watchlist {
                id: r.get(0)?,
                name: r.get(1)?,
                symbols: vec![],
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut symbols = tx.prepare(
        "SELECT exchange, symbol FROM watchlist_symbols WHERE watchlist = ?1 ORDER BY position",
    )?;
    for list in &mut lists {
        let rows = symbols.query_map([list.id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (exchange, symbol) = row?;
            let key = InstrumentKey::new(parse(exchange)?, symbol);
            list.symbols.push(key);
        }
    }
    Ok(Watchlists { revision, lists })
}

/// Writes checked lists in place of the stored ones.
fn write(tx: &Transaction<'_>, lists: &[Watchlist]) -> StoreResult<()> {
    tx.execute("DELETE FROM watchlists", [])?;
    for (position, list) in (0i64..).zip(lists) {
        tx.execute(
            "INSERT INTO watchlists (id, name, position) VALUES (?1, ?2, ?3)",
            params![list.id, list.name, position],
        )?;
        let id = tx.last_insert_rowid();
        for (position, key) in (0i64..).zip(&list.symbols) {
            tx.execute(
                "INSERT INTO watchlist_symbols (watchlist, position, exchange, symbol)
                 VALUES (?1, ?2, ?3, ?4)",
                params![id, position, code(&key.exchange), key.symbol],
            )?;
        }
    }
    tx.execute("UPDATE watchlists_state SET revision = revision + 1", [])?;
    Ok(())
}

impl Store {
    pub fn watchlists(&self) -> StoreResult<Watchlists> {
        self.with_conn(|c| read(&c.transaction()?))
    }

    /// Saves `lists` in place of all there are, if those are still at
    /// `revision`.
    pub fn save_watchlists(&self, revision: u64, mut lists: Vec<Watchlist>) -> StoreResult<Saved> {
        self.with_conn(|c| {
            let tx = c.transaction()?;
            let now = read(&tx)?;
            if now.revision != revision {
                return Ok(Saved::Changed);
            }
            if let Err(why) = check(&mut lists) {
                return Ok(Saved::Refused(why));
            }
            let ids: Vec<_> = lists.iter().filter_map(|l| l.id).collect();
            for (i, id) in ids.iter().enumerate() {
                if ids[..i].contains(id) || !now.lists.iter().any(|l| l.id == Some(*id)) {
                    return Ok(Saved::Refused(format!("there is no one watchlist {id}")));
                }
            }
            write(&tx, &lists)?;
            let saved = read(&tx)?;
            tx.commit()?;
            Ok(Saved::Yes(saved))
        })
    }

    /// Whether this starter list was made before.
    pub fn has_starter(&self, starter: Starter) -> StoreResult<bool> {
        let sql = format!("SELECT {} FROM watchlists_state", starter.column());
        self.with_conn(|c| Ok(c.query_row(&sql, [], |r| r.get(0))?))
    }

    /// Adds a starter list, first of all or last, unless it was made before.
    /// A list of yours with its name is left as it is, and counts as it.
    /// Returns the new revision if anything was added.
    pub fn add_starter(
        &self,
        starter: Starter,
        name: &str,
        symbols: Vec<InstrumentKey>,
    ) -> StoreResult<Option<u64>> {
        let done = format!("UPDATE watchlists_state SET {} = 1", starter.column());
        let made = format!("SELECT {} FROM watchlists_state", starter.column());
        self.with_conn(|c| {
            let tx = c.transaction()?;
            if tx.query_row(&made, [], |r| r.get(0))? {
                return Ok(None);
            }
            tx.execute(&done, [])?;
            let mut lists = read(&tx)?.lists;
            let taken = lists
                .iter()
                .any(|l| l.name.to_lowercase() == name.to_lowercase());
            let mut added = None;
            if !taken {
                let list = Watchlist {
                    id: None,
                    name: name.to_owned(),
                    symbols,
                };
                match starter {
                    Starter::Futures => lists.push(list),
                    Starter::Nifty50 => lists.insert(0, list),
                }
                check(&mut lists).map_err(crate::StoreError::Corrupt)?;
                write(&tx, &lists)?;
                added = Some(read(&tx)?.revision);
            }
            tx.commit()?;
            Ok(added)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prism_core::Exchange;

    fn key(symbol: &str) -> InstrumentKey {
        InstrumentKey::new(Exchange::Nse, symbol)
    }

    fn list(id: Option<i64>, name: &str, symbols: &[&str]) -> Watchlist {
        Watchlist {
            id,
            name: name.into(),
            symbols: symbols.iter().map(|s| key(s)).collect(),
        }
    }

    fn store() -> Store {
        Store::open_in_memory().unwrap()
    }

    fn save(store: &Store, lists: Vec<Watchlist>) -> Watchlists {
        let revision = store.watchlists().unwrap().revision;
        match store.save_watchlists(revision, lists).unwrap() {
            Saved::Yes(saved) => saved,
            other => panic!("{other:?}"),
        }
    }

    fn refused(store: &Store, lists: Vec<Watchlist>) -> String {
        let before = store.watchlists().unwrap();
        let saved = store.save_watchlists(before.revision, lists).unwrap();
        assert_eq!(store.watchlists().unwrap(), before, "nothing is saved");
        match saved {
            Saved::Refused(why) => why,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn lists_keep_their_order_names_and_ids() {
        let store = store();
        assert_eq!(store.watchlists().unwrap().lists, []);
        let saved = save(
            &store,
            vec![
                list(None, " IT ", &["tcs", "INFY"]),
                list(None, "Banks", &[]),
            ],
        );
        let [it, banks] = [0, 1].map(|i: usize| saved.lists[i].id);
        assert_eq!(
            saved.lists,
            [list(it, "IT", &["TCS", "INFY"]), list(banks, "Banks", &[])]
        );
        // Swapped, renamed, with a new one between.
        let saved = save(
            &store,
            vec![
                list(banks, "Lenders", &["SBIN"]),
                list(None, "New", &[]),
                list(it, "IT", &["INFY", "TCS"]),
            ],
        );
        assert_eq!(saved, store.watchlists().unwrap());
        assert_eq!((saved.lists[0].id, saved.lists[2].id), (banks, it));
        assert!(![it, banks].contains(&saved.lists[1].id));
        assert_eq!(saved.lists[2].symbols, [key("INFY"), key("TCS")]);
    }

    #[test]
    fn an_id_is_never_used_again() {
        let store = store();
        let first = save(&store, vec![list(None, "A", &[])]).lists[0].id;
        save(&store, vec![]);
        let second = save(&store, vec![list(None, "A", &[])]).lists[0].id;
        assert_ne!(first, second);
        assert!(refused(&store, vec![list(first, "A", &[])]).contains("no one watchlist"));
    }

    #[test]
    fn a_save_that_missed_another_is_not_made() {
        let store = store();
        let seen = store.watchlists().unwrap().revision;
        let saved = save(&store, vec![list(None, "A", &[])]);
        assert_eq!(store.save_watchlists(seen, vec![]).unwrap(), Saved::Changed);
        assert_eq!(store.watchlists().unwrap(), saved);
    }

    #[test]
    fn a_list_holds_fifty_symbols() {
        let store = store();
        let mut symbols: Vec<_> = (0..50).map(|i| format!("S{i}")).collect();
        let of = |symbols: &[String]| {
            let symbols: Vec<_> = symbols.iter().map(String::as_str).collect();
            vec![list(None, "Many", &symbols)]
        };
        let why = {
            symbols.push("ONEMORE".into());
            refused(&store, of(&symbols))
        };
        assert!(why.contains("50") && why.contains("51"), "{why}");
        symbols.pop();
        assert_eq!(save(&store, of(&symbols)).lists[0].symbols.len(), 50);
    }

    #[test]
    fn what_makes_no_sense_is_refused() {
        let store = store();
        for (lists, said) in [
            (vec![list(None, "  ", &[])], "needs a name"),
            (vec![list(None, &"x".repeat(41), &[])], "40 characters"),
            (
                vec![list(None, "It", &[]), list(None, "IT", &[])],
                "two watchlists",
            ),
            (vec![list(None, "A", &["INFY", "infy "])], "twice"),
            (vec![list(None, "A", &[" "])], "empty"),
            (vec![list(Some(9), "A", &[])], "no one watchlist 9"),
        ] {
            let why = refused(&store, lists);
            assert!(why.contains(said), "{why}");
        }
    }

    #[test]
    fn a_starter_list_is_made_once() {
        let store = store();
        let add = |starter, name| store.add_starter(starter, name, vec![key("INFY")]).unwrap();
        assert_eq!(add(Starter::Futures, "Futures"), Some(1));
        assert!(!store.has_starter(Starter::Nifty50).unwrap());
        assert_eq!(add(Starter::Nifty50, "NIFTY 50"), Some(2));
        let names = || -> Vec<_> {
            let lists = store.watchlists().unwrap().lists;
            lists.into_iter().map(|l| l.name).collect()
        };
        assert_eq!(names(), ["NIFTY 50", "Futures"]);
        save(&store, vec![]);
        assert!(store.has_starter(Starter::Nifty50).unwrap());
        assert_eq!(add(Starter::Nifty50, "NIFTY 50"), None);
        assert_eq!(names(), [""; 0], "deleted, it stays away");
    }

    #[test]
    fn your_own_list_of_that_name_is_kept() {
        let store = store();
        let mine = save(&store, vec![list(None, "Nifty 50", &["TCS"])]);
        let added = store
            .add_starter(Starter::Nifty50, "NIFTY 50", vec![key("INFY")])
            .unwrap();
        assert_eq!(added, None);
        assert_eq!(store.watchlists().unwrap(), mine);
        assert!(store.has_starter(Starter::Nifty50).unwrap());
    }
}
