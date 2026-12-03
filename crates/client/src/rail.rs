//! The server rail's order and folders (#737, #738), apart from drawing.
//!
//! Both are synced settings: `server_order` lists server addresses top to bottom, and
//! `server_folders` groups some of them. A folder shows where its first server is.

use serde::{Deserialize, Serialize};

/// More than anyone joins or makes; synced values from elsewhere are cut here.
pub const MAX_SAVED: usize = 500;
pub const MAX_FOLDERS: usize = 100;
/// A folder name's length, in characters.
pub const MAX_NAME: usize = 40;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Folder {
    pub id: String,
    /// Empty: the folder is called by its servers' names.
    pub name: String,
    /// An accent ID (see `ui::theme`); empty for the app's accent.
    pub color: String,
    /// Server addresses, including ones this device doesn't know (yet).
    pub servers: Vec<String>,
}

/// A place at the top of the rail: a server or a folder of servers (by index into the
/// server list).
#[derive(Clone, Debug, PartialEq)]
pub enum Entry {
    Server(usize),
    Folder(Folder, Vec<usize>),
}

/// What is moved.
#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    Server(usize),
    Folder(String),
}

/// Where it goes.
#[derive(Clone, Debug, PartialEq)]
pub enum Place {
    /// At the top, before this server or folder; `None` at the end.
    Before(Option<Item>),
    /// In the folder, before this server of it; `None` at its end.
    InFolder(String, Option<usize>),
    /// Onto a server at the top: the two make a new folder with this ID.
    Merge(usize, String),
}

/// A button in the rail as shown, top to bottom.
#[derive(Clone, Debug, PartialEq)]
pub enum Row {
    Top(usize),
    Header(String),
    Member(String, usize),
}

/// How a drop is shown: a line at a height, or a ring around a row.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mark {
    Line(f32),
    Onto(usize),
}

/// Indices into `servers`: the saved ones in their saved order, then the rest as joined.
pub fn arrange(servers: &[&str], saved: &[String]) -> Vec<usize> {
    let saved = &saved[..saved.len().min(MAX_SAVED)];
    let mut order: Vec<usize> = (0..servers.len()).collect();
    order.sort_by_key(|index| {
        (saved.iter().position(|saved| saved == servers[*index])).unwrap_or(usize::MAX)
    });
    order
}

/// The rail: servers in their order, the ones in a folder gathered where its first is.
pub fn layout(servers: &[&str], order: &[String], folders: &[Folder]) -> Vec<Entry> {
    let folders = &folders[..folders.len().min(MAX_FOLDERS)];
    let folder_of: Vec<Option<usize>> = (servers.iter())
        .map(|address| {
            (folders.iter()).position(|folder| {
                let servers = &folder.servers[..folder.servers.len().min(MAX_SAVED)];
                servers.iter().any(|saved| saved == address)
            })
        })
        .collect();
    let arranged = arrange(servers, order);
    let mut shown = vec![false; folders.len()];
    let mut entries = Vec::new();
    for &index in &arranged {
        match folder_of[index] {
            Some(folder) if !shown[folder] => {
                shown[folder] = true;
                let members = (arranged.iter().copied())
                    .filter(|other| folder_of[*other] == Some(folder))
                    .collect();
                entries.push(Entry::Folder(folders[folder].clone(), members));
            }
            Some(_) => {}
            None => entries.push(Entry::Server(index)),
        }
    }
    entries
}

/// The order to save once this device shows its servers as `shown`. Servers this device
/// doesn't know (joined on another one) keep their saved places; the slots of the known
/// ones take `shown` in turn, and known servers not saved yet go last.
pub fn merged(saved: &[String], shown: &[String]) -> Vec<String> {
    let mut next = shown.iter();
    let mut order: Vec<String> = (saved.iter().take(MAX_SAVED))
        .filter_map(|address| match shown.contains(address) {
            true => next.next().cloned(),
            false => Some(address.clone()),
        })
        .collect();
    order.extend(next.cloned());
    order
}

/// The settings for this rail: the order and the folders. A device that hasn't synced
/// every server yet loses none: their addresses keep their places in the `saved` order
/// and in their folders, and saved folders with none of this device's servers, which it
/// doesn't show, stay as they are.
pub fn save(
    entries: &[Entry],
    servers: &[&str],
    (saved_order, saved_folders): (&[String], &[Folder]),
) -> (Vec<String>, Vec<Folder>) {
    let (mut order, mut folders) = (Vec::new(), Vec::new());
    for entry in entries {
        match entry {
            Entry::Server(index) => order.push(servers[*index].to_owned()),
            Entry::Folder(folder, members) => {
                let mut kept: Vec<String> = members.iter().map(|i| servers[*i].into()).collect();
                order.extend(kept.iter().cloned());
                let unknown = (folder.servers.iter())
                    .take(MAX_SAVED)
                    .filter(|saved| !servers.contains(&saved.as_str()));
                kept.extend(unknown.cloned());
                if !kept.is_empty() {
                    folders.push(Folder {
                        servers: kept,
                        ..folder.clone()
                    });
                }
            }
        }
    }
    let unseen = (saved_folders.iter().take(MAX_FOLDERS)).filter(|folder| {
        let known = |address: &String| servers.contains(&address.as_str());
        !folder.servers.iter().take(MAX_SAVED).any(known)
    });
    let room = MAX_FOLDERS.saturating_sub(folders.len());
    folders.extend(unseen.take(room).cloned());
    (merged(saved_order, &order), folders)
}

/// Whether one more folder fits, counting the saved ones this device doesn't show.
pub fn folder_room(entries: &[Entry], servers: &[&str], saved: (&[String], &[Folder])) -> bool {
    save(entries, servers, saved).1.len() < MAX_FOLDERS
}

fn top(entries: &[Entry], item: &Item) -> Option<usize> {
    entries.iter().position(|entry| match (entry, item) {
        (Entry::Server(index), Item::Server(other)) => index == other,
        (Entry::Folder(folder, _), Item::Folder(id)) => folder.id == *id,
        _ => false,
    })
}

fn folder_mut<'a>(entries: &'a mut [Entry], id: &str) -> Option<&'a mut Vec<usize>> {
    entries.iter_mut().find_map(|entry| match entry {
        Entry::Folder(folder, members) if folder.id == id => Some(members),
        _ => None,
    })
}

/// The folder a server is in.
pub fn folder_of(entries: &[Entry], server: usize) -> Option<&Folder> {
    entries.iter().find_map(|entry| match entry {
        Entry::Folder(folder, members) if members.contains(&server) => Some(folder),
        _ => None,
    })
}

/// Take the item out, wherever it is. A folder emptied this way stays until saved.
fn take(entries: &mut Vec<Entry>, item: &Item) -> Option<Entry> {
    if let Some(at) = top(entries, item) {
        return Some(entries.remove(at));
    }
    let Item::Server(index) = item else {
        return None;
    };
    for entry in entries.iter_mut() {
        if let Entry::Folder(_, members) = entry
            && let Some(at) = members.iter().position(|member| member == index)
        {
            members.remove(at);
            return Some(Entry::Server(*index));
        }
    }
    None
}

/// The rail with the item moved to the place.
pub fn apply(entries: &[Entry], item: &Item, place: &Place) -> Vec<Entry> {
    let mut entries = entries.to_vec();
    let Some(moving) = take(&mut entries, item) else {
        return entries;
    };
    let before = |entries: &[Entry], target: &Option<Item>| {
        (target.as_ref())
            .and_then(|target| top(entries, target))
            .unwrap_or(entries.len())
    };
    match place {
        Place::InFolder(id, next) => {
            if let Entry::Server(index) = moving
                && let Some(members) = folder_mut(&mut entries, id)
            {
                let at = (next.and_then(|next| members.iter().position(|m| *m == next)))
                    .unwrap_or(members.len());
                members.insert(at, index);
            } else {
                // A folder can't go in a folder, and a folder that went away: at the end.
                entries.push(moving);
            }
        }
        Place::Merge(target, id) => match (top(&entries, &Item::Server(*target)), &moving) {
            (Some(at), Entry::Server(index)) => {
                let folder = Folder {
                    id: id.clone(),
                    ..Folder::default()
                };
                entries[at] = Entry::Folder(folder, vec![*target, *index]);
            }
            _ => entries.push(moving),
        },
        Place::Before(target) => {
            let at = before(&entries, target);
            entries.insert(at, moving);
        }
    }
    entries
}

fn swap<T>(list: &mut [T], at: usize, up: bool) -> Option<()> {
    let other = if up { at.checked_sub(1)? } else { at + 1 };
    (other < list.len()).then(|| list.swap(at, other))
}

/// The item one place up or down: among the top places, or inside its folder.
pub fn step(entries: &[Entry], item: &Item, up: bool) -> Option<Vec<Entry>> {
    let mut entries = entries.to_vec();
    if let Some(at) = top(&entries, item) {
        swap(&mut entries, at, up)?;
        return Some(entries);
    }
    let Item::Server(index) = item else {
        return None;
    };
    let members = entries.iter_mut().find_map(|entry| match entry {
        Entry::Folder(_, members) if members.contains(index) => Some(members),
        _ => None,
    })?;
    let at = members.iter().position(|member| member == index)?;
    swap(members, at, up)?;
    Some(entries)
}

/// The server in a new folder of its own, where it was.
pub fn new_folder(entries: &[Entry], server: usize, id: String) -> Vec<Entry> {
    let mut entries = out_of_folder(entries, server);
    if let Some(at) = top(&entries, &Item::Server(server)) {
        let folder = Folder {
            id,
            ..Folder::default()
        };
        entries[at] = Entry::Folder(folder, vec![server]);
    }
    entries
}

/// The server out of its folder, right after it.
pub fn out_of_folder(entries: &[Entry], server: usize) -> Vec<Entry> {
    let mut entries = entries.to_vec();
    let Some(at) = (entries.iter())
        .position(|entry| matches!(entry, Entry::Folder(_, members) if members.contains(&server)))
    else {
        return entries;
    };
    if let Entry::Folder(_, members) = &mut entries[at] {
        members.retain(|member| *member != server);
    }
    entries.insert(at + 1, Entry::Server(server));
    entries
}

/// The folder gone, its servers in its place.
pub fn ungroup(entries: &[Entry], id: &str) -> Vec<Entry> {
    (entries.iter())
        .flat_map(|entry| match entry {
            Entry::Folder(folder, members) if folder.id == id => {
                members.iter().map(|m| Entry::Server(*m)).collect()
            }
            entry => vec![entry.clone()],
        })
        .collect()
}

/// Where the dragged item lands with the pointer at `y`, given the other rows as shown
/// (not the dragged one, nor a dragged folder's servers) with their top and bottom.
/// A server over the middle of another server at the top, or of a folder, goes into it;
/// onto a server only with a `new_id` (none when no more folders fit).
pub fn place_at(
    rows: &[(Row, f32, f32)],
    item: &Item,
    y: f32,
    new_id: Option<&str>,
) -> (Place, Mark) {
    let server = matches!(item, Item::Server(_));
    let rows: Vec<(usize, &(Row, f32, f32))> = (rows.iter().enumerate())
        .filter(|(_, (row, ..))| server || !matches!(row, Row::Member(..)))
        .collect();
    if server {
        for (at, (row, top, bottom)) in &rows {
            let quarter = (bottom - top) / 4.0;
            if y < top + quarter || y > bottom - quarter {
                continue;
            }
            match (row, new_id) {
                (Row::Top(target), Some(id)) => {
                    return (Place::Merge(*target, id.into()), Mark::Onto(*at));
                }
                (Row::Header(id), _) => {
                    return (Place::InFolder(id.clone(), None), Mark::Onto(*at));
                }
                _ => {}
            }
        }
    }
    let slot = rows
        .iter()
        .filter(|(_, (_, top, bottom))| (top + bottom) / 2.0 < y)
        .count();
    let (previous, next) = (
        slot.checked_sub(1).and_then(|i| rows.get(i)),
        rows.get(slot),
    );
    let line = match (previous, next) {
        (Some((_, (_, _, bottom))), Some((_, (_, top, _)))) => (bottom + top) / 2.0,
        (None, Some((_, (_, top, _)))) => top - 2.0,
        (Some((_, (_, _, bottom))), None) => bottom + 2.0,
        (None, None) => y,
    };
    let place = match next.map(|(_, (row, ..))| row) {
        Some(Row::Member(id, before)) if server => Place::InFolder(id.clone(), Some(*before)),
        Some(Row::Top(index)) => Place::Before(Some(Item::Server(*index))),
        Some(Row::Header(id)) => Place::Before(Some(Item::Folder(id.clone()))),
        _ => Place::Before(None),
    };
    (place, Mark::Line(line))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SERVERS: [&str; 5] = [
        "https://a/",
        "https://b/",
        "https://c/",
        "https://d/",
        "https://e/",
    ];

    fn folder(id: &str, servers: &[usize]) -> Folder {
        Folder {
            id: id.into(),
            servers: servers.iter().map(|i| SERVERS[*i].to_owned()).collect(),
            ..Folder::default()
        }
    }

    fn shape(entries: &[Entry]) -> String {
        let names = |i: &usize| SERVERS[*i][8..9].to_owned();
        (entries.iter())
            .map(|entry| match entry {
                Entry::Server(i) => names(i),
                Entry::Folder(folder, members) => {
                    let inside: String = members.iter().map(names).collect();
                    format!("{}[{inside}]", folder.id)
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn saved_servers_come_first_in_their_order_then_the_rest() {
        let servers = &SERVERS[..4];
        assert_eq!(arrange(servers, &[]), [0, 1, 2, 3]);
        let saved = [
            "https://c/".into(),
            "https://gone/".into(),
            "https://a/".into(),
        ];
        assert_eq!(arrange(servers, &saved), [2, 0, 1, 3]);
    }

    #[test]
    fn a_folder_shows_where_its_first_server_is() {
        let order: Vec<String> = ["https://c/", "https://a/", "https://b/", "https://e/"]
            .map(String::from)
            .into();
        let rail = layout(&SERVERS, &order, &[folder("f", &[1, 4])]);
        assert_eq!(shape(&rail), "c a f[be] d");
        // Saving keeps it, and a server this device doesn't have stays in the folder.
        let mut kept = folder("f", &[1, 4]);
        kept.servers.push("https://elsewhere/".into());
        let rail = layout(&SERVERS, &order, &[kept]);
        let (order, folders) = save(&rail, &SERVERS, (&[], &[]));
        assert_eq!(
            order,
            [
                "https://c/",
                "https://a/",
                "https://b/",
                "https://e/",
                "https://d/"
            ]
        );
        assert_eq!(
            folders[0].servers,
            ["https://b/", "https://e/", "https://elsewhere/"]
        );
    }

    #[test]
    fn servers_move_in_out_and_into_new_folders() {
        let rail = layout(&SERVERS, &[], &[folder("f", &[1, 2])]);
        assert_eq!(shape(&rail), "a f[bc] d e");
        // Onto another server: a new folder of the two.
        let rail = apply(&rail, &Item::Server(4), &Place::Merge(0, "g".into()));
        assert_eq!(shape(&rail), "g[ae] f[bc] d");
        // Into a folder before one of its servers, and out to the top.
        let rail = apply(
            &rail,
            &Item::Server(3),
            &Place::InFolder("f".into(), Some(2)),
        );
        assert_eq!(shape(&rail), "g[ae] f[bdc]");
        let rail = apply(
            &rail,
            &Item::Server(1),
            &Place::Before(Some(Item::Folder("g".into()))),
        );
        assert_eq!(shape(&rail), "b g[ae] f[dc]");
        // A whole folder moves; it can't go into another.
        let rail = apply(&rail, &Item::Folder("f".into()), &Place::Before(None));
        assert_eq!(shape(&rail), "b g[ae] f[dc]");
        let rail = apply(
            &rail,
            &Item::Folder("f".into()),
            &Place::InFolder("g".into(), None),
        );
        assert_eq!(shape(&rail), "b g[ae] f[dc]");
        // The last server out: the empty folder isn't saved.
        let rail = apply(&rail, &Item::Server(3), &Place::Before(None));
        let rail = apply(&rail, &Item::Server(2), &Place::Before(None));
        assert_eq!(shape(&rail), "b g[ae] f[] d c");
        let (_, folders) = save(&rail, &SERVERS, (&[], &[folder("f", &[1, 2])]));
        assert_eq!(folders.len(), 1);
    }

    #[test]
    fn folders_of_servers_this_device_lacks_survive_a_save() {
        let elsewhere = Folder {
            id: "w".into(),
            servers: vec!["https://x/".into(), "https://y/".into()],
            ..Folder::default()
        };
        let saved = [folder("f", &[1, 2]), elsewhere.clone()];
        let rail = layout(&SERVERS, &[], &saved);
        assert_eq!(shape(&rail), "a f[bc] d e");
        let rail = apply(&rail, &Item::Server(4), &Place::Before(None));
        let (_, folders) = save(&rail, &SERVERS, (&[], &saved));
        assert_eq!(folders, [saved[0].clone(), elsewhere.clone()]);
        // Removing a folder of known servers still removes it.
        let rail = ungroup(&rail, "f");
        let (_, folders) = save(&rail, &SERVERS, (&[], &saved));
        assert_eq!(folders, [elsewhere]);
    }

    /// X sits alone in a folder between A and B. A device without X saves its rail, and
    /// the device with X still shows that folder between them.
    #[test]
    fn a_folder_of_servers_this_device_lacks_keeps_its_place() {
        let with_x = ["https://a/", "https://x/", "https://b/"];
        let order: Vec<String> = with_x.map(String::from).into();
        let folders = [Folder {
            id: "f".into(),
            servers: vec!["https://x/".into()],
            ..Folder::default()
        }];
        let without_x = ["https://a/", "https://b/"];
        let rail = layout(&without_x, &order, &folders);
        assert_eq!(rail, [Entry::Server(0), Entry::Server(1)]);
        let (order, folders) = save(&rail, &without_x, (&order, &folders));
        assert_eq!(order, with_x);
        let rail = layout(&with_x, &order, &folders);
        assert_eq!(
            rail,
            [
                Entry::Server(0),
                Entry::Folder(folders[0].clone(), vec![1]),
                Entry::Server(2)
            ]
        );
    }

    /// With one folder short of the cap shown and one more this device can't show, there
    /// is no room for a new folder, which would push the hidden one out.
    #[test]
    fn at_the_cap_hidden_folders_leave_no_room_for_a_new_one() {
        let addresses: Vec<String> = (0..MAX_FOLDERS).map(|i| format!("https://s{i}/")).collect();
        let servers: Vec<&str> = addresses.iter().map(String::as_str).collect();
        let one = |id: String, address: &str| Folder {
            id,
            servers: vec![address.into()],
            ..Folder::default()
        };
        let mut folders: Vec<Folder> = (servers.iter().take(MAX_FOLDERS - 2).enumerate())
            .map(|(i, address)| one(i.to_string(), address))
            .collect();
        folders.push(one("hidden".into(), "https://elsewhere/"));
        let rail = layout(&servers, &[], &folders);
        assert!(folder_room(&rail, &servers, (&[], &folders)));
        let at = folders.len() - 1;
        folders.insert(at, one("last".into(), servers[MAX_FOLDERS - 2]));
        let rail = layout(&servers, &[], &folders);
        assert!(!folder_room(&rail, &servers, (&[], &folders)));
        // A drop onto a server then lands beside it instead of making a folder.
        let rows = [(Row::Top(0), 0.0, 40.0), (Row::Top(1), 50.0, 90.0)];
        let server = Item::Server(2);
        assert_eq!(
            place_at(&rows, &server, 25.0, None).0,
            Place::Before(Some(Item::Server(1)))
        );
    }

    #[test]
    fn menu_moves_step_new_leave_and_ungroup() {
        let rail = layout(&SERVERS, &[], &[folder("f", &[1, 2])]);
        let rail = step(&rail, &Item::Server(0), false).unwrap();
        assert_eq!(shape(&rail), "f[bc] a d e");
        assert!(step(&rail, &Item::Folder("f".into()), true).is_none());
        let rail = step(&rail, &Item::Server(2), true).unwrap();
        assert_eq!(shape(&rail), "f[cb] a d e");
        assert!(step(&rail, &Item::Server(1), false).is_none());
        let rail = new_folder(&rail, 3, "n".into());
        assert_eq!(shape(&rail), "f[cb] a n[d] e");
        let rail = out_of_folder(&rail, 2);
        assert_eq!(shape(&rail), "f[b] c a n[d] e");
        let rail = ungroup(&rail, "n");
        assert_eq!(shape(&rail), "f[b] c a d e");
        assert_eq!(folder_of(&rail, 1).map(|f| f.id.as_str()), Some("f"));
    }

    #[test]
    fn the_pointer_picks_a_gap_a_server_or_a_folder() {
        // a, an open folder f with b and c, then d; 50 px apart, 40 px high.
        let rows = [
            (Row::Top(0), 0.0, 40.0),
            (Row::Header("f".into()), 50.0, 90.0),
            (Row::Member("f".into(), 1), 100.0, 140.0),
            (Row::Member("f".into(), 2), 150.0, 190.0),
            (Row::Top(3), 200.0, 240.0),
        ];
        let server = Item::Server(4);
        let at = |y| place_at(&rows, &server, y, Some("new"));
        assert_eq!(
            at(-5.0),
            (Place::Before(Some(Item::Server(0))), Mark::Line(-2.0))
        );
        assert_eq!(at(20.0), (Place::Merge(0, "new".into()), Mark::Onto(0)));
        assert_eq!(at(70.0), (Place::InFolder("f".into(), None), Mark::Onto(1)));
        assert_eq!(at(95.0).0, Place::InFolder("f".into(), Some(1)));
        assert_eq!(at(145.0).0, Place::InFolder("f".into(), Some(2)));
        // Below the folder's last server: out of it.
        assert_eq!(
            at(195.0),
            (Place::Before(Some(Item::Server(3))), Mark::Line(195.0))
        );
        assert_eq!(at(260.0), (Place::Before(None), Mark::Line(242.0)));
        // A folder only lands between the top places.
        let folder = Item::Folder("g".into());
        assert_eq!(
            place_at(&rows, &folder, 30.0, Some("new")).0,
            Place::Before(Some(Item::Folder("f".into())))
        );
        assert_eq!(
            place_at(&rows, &folder, 120.0, Some("new")).0,
            Place::Before(Some(Item::Server(3)))
        );
    }
}
