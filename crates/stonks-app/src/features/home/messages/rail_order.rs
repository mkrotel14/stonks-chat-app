//! Local presentation order, independent of conversation pin membership.

use super::pins::Scope;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    io,
    path::Path,
    sync::Mutex,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::features) enum RailSection {
    Pins,
    Servers,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::features) enum Insertion {
    Before,
    After,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub(super) struct RailOrder {
    pins: Vec<String>,
    servers: Vec<String>,
}

type Store = BTreeMap<String, BTreeMap<String, RailOrder>>;

impl RailOrder {
    pub(super) fn arrange<T>(
        &self,
        section: RailSection,
        items: &mut [T],
        id: impl Fn(&T) -> &str,
    ) {
        let order = match section {
            RailSection::Pins => &self.pins,
            RailSection::Servers => &self.servers,
        };
        if order.is_empty() {
            return;
        }
        let mut ranks = HashMap::with_capacity(order.len());
        for (rank, id) in order.iter().enumerate() {
            ranks.entry(id.as_str()).or_insert(rank);
        }
        // Ignore absent IDs. New entries follow saved entries in their original order.
        items.sort_by_key(|item| ranks.get(id(item)).copied().unwrap_or(usize::MAX));
    }
}

/// Move a live item relative to another live item in the same section.
pub(in crate::features) fn move_rail_item(
    items: &mut [String],
    source: &str,
    target: &str,
    insertion: Insertion,
) -> bool {
    if source == target {
        return false;
    }
    let (Some(from), Some(target)) = (
        items.iter().position(|id| id == source),
        items.iter().position(|id| id == target),
    ) else {
        return false;
    };
    let to = target + usize::from(insertion == Insertion::After) - usize::from(from < target);
    match from.cmp(&to) {
        std::cmp::Ordering::Less => items[from..=to].rotate_left(1),
        std::cmp::Ordering::Greater => items[to..=from].rotate_right(1),
        std::cmp::Ordering::Equal => return false,
    }
    true
}

fn load(path: &Path) -> io::Result<Store> {
    match std::fs::File::open(path) {
        Ok(file) => Ok(serde_json::from_reader(io::BufReader::new(file))?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Store::new()),
        Err(error) => Err(error),
    }
}

pub(super) fn read(path: &Path, scope: &Scope) -> io::Result<RailOrder> {
    Ok(load(path)?
        .get_mut(&scope.0)
        .and_then(|accounts| accounts.remove(&scope.1))
        .unwrap_or_default())
}

pub(super) fn write(
    path: &Path,
    scope: &Scope,
    section: RailSection,
    ids: Vec<String>,
) -> io::Result<RailOrder> {
    static WRITE: Mutex<()> = Mutex::new(());
    let _guard = WRITE
        .lock()
        .map_err(|_| io::Error::other("Rail order store lock poisoned"))?;
    let mut store = load(path)?;
    let order = store
        .entry(scope.0.clone())
        .or_default()
        .entry(scope.1.clone())
        .or_default();
    match section {
        RailSection::Pins => order.pins = ids,
        RailSection::Servers => order.servers = ids,
    }
    let order = order.clone();

    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("No settings directory"))?;
    std::fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(file.as_file_mut(), &store)?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|err| err.error)?;
    Ok(order)
}

#[cfg(test)]
mod tests {
    use super::{super::pins, Insertion::*, RailSection::*, *};

    fn ids<const N: usize>(values: [&str; N]) -> Vec<String> {
        values.map(String::from).into()
    }

    #[test]
    fn drop_before_and_after_work_in_both_directions() {
        for (source, target, insertion, expected) in [
            ("a", "c", Before, ["b", "a", "c", "d"]),
            ("a", "c", After, ["b", "c", "a", "d"]),
            ("d", "b", Before, ["a", "d", "b", "c"]),
            ("d", "b", After, ["a", "b", "d", "c"]),
            ("a", "d", After, ["b", "c", "d", "a"]),
            ("d", "a", Before, ["d", "a", "b", "c"]),
        ] {
            let mut items = ids(["a", "b", "c", "d"]);
            assert!(move_rail_item(&mut items, source, target, insertion));
            assert_eq!(items, expected);
        }
    }

    #[test]
    fn drop_rejects_missing_self_and_already_adjacent_items() {
        let mut items = ids(["a", "b", "c"]);
        for (source, target, insertion) in [
            ("a", "a", After),
            ("stale", "b", After),
            ("a", "stale", Before),
            ("a", "b", Before),
            ("b", "a", After),
        ] {
            assert!(!move_rail_item(&mut items, source, target, insertion));
            assert_eq!(items, ["a", "b", "c"]);
        }
    }

    #[test]
    fn saved_order_ignores_stale_ids_and_appends_new_ones_stably() {
        let order = RailOrder {
            servers: ids(["b", "gone", "a", "b"]),
            ..Default::default()
        };
        let mut live = ["new-b", "a", "new-a", "b"];
        order.arrange(Servers, &mut live, |id| id);
        assert_eq!(live, ["b", "a", "new-b", "new-a"]);
    }

    #[test]
    fn rail_order_survives_reload_without_changing_pins_or_other_scopes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rail-order.json");
        let pins_path = dir.path().join("conversation-pins.json");
        let scope = |deployment: &str, account: &str| (deployment.into(), account.into());
        let alice = scope("one", "alice");
        let bob = scope("one", "bob");
        let other = scope("two", "alice");
        std::fs::write(&pins_path, r#"{"one":{"alice":["dm-a","dm-b","hidden"]}}"#).unwrap();
        let original_pins = std::fs::read(&pins_path).unwrap();
        assert!(read(&path, &alice).unwrap().pins.is_empty());

        write(&path, &alice, Pins, ids(["dm-b", "dm-a"])).unwrap();
        write(&path, &bob, Servers, ids(["bob-server"])).unwrap();
        write(&path, &other, Pins, ids(["other-pin"])).unwrap();
        write(&path, &alice, Servers, ids(["server-b", "server-a"])).unwrap();

        let saved = read(&path, &alice).unwrap();
        assert_eq!(saved.pins, ["dm-b", "dm-a"]);
        assert_eq!(saved.servers, ["server-b", "server-a"]);
        assert_eq!(read(&path, &bob).unwrap().servers, ["bob-server"]);
        assert_eq!(read(&path, &other).unwrap().pins, ["other-pin"]);
        assert_eq!(std::fs::read(&pins_path).unwrap(), original_pins);
        let pins = pins::toggle(&pins_path, &alice, "new-pin".into()).unwrap();
        assert_eq!(
            pins.into_iter().collect::<Vec<_>>(),
            ["dm-a", "dm-b", "hidden", "new-pin"]
        );
        assert_eq!(read(&path, &alice).unwrap().pins, ["dm-b", "dm-a"]);
    }

    #[test]
    fn corrupt_order_file_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rail-order.json");
        std::fs::write(&path, "invalid").unwrap();
        let scope = ("one".into(), "alice".into());
        assert!(read(&path, &scope).is_err());
        assert!(write(&path, &scope, Servers, ids(["s"])).is_err());
        assert_eq!(std::fs::read_to_string(path).unwrap(), "invalid");
    }
}
