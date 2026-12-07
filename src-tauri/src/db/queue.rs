//! Persisted unified play queue and playback state.

use super::now_iso;
use crate::error::{AppError, AppResult};
use crate::model::Track;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RepeatMode {
    Off,
    All,
    One,
}

impl RepeatMode {
    fn as_str(&self) -> &'static str {
        match self {
            RepeatMode::Off => "off",
            RepeatMode::All => "all",
            RepeatMode::One => "one",
        }
    }
    fn parse(s: &str) -> Self {
        match s {
            "all" => RepeatMode::All,
            "one" => RepeatMode::One,
            _ => RepeatMode::Off,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PlaybackState {
    pub current_index: Option<usize>,
    pub position_ms: u64,
    pub volume: f64,
    pub shuffle: bool,
    pub repeat_mode: RepeatMode,
    pub spotify_device_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct QueueSnapshot {
    pub items: Vec<Track>,
    pub state: PlaybackState,
}

pub fn get_state(conn: &Connection) -> AppResult<PlaybackState> {
    Ok(conn.query_row(
        "SELECT current_index, position_ms, volume, shuffle, repeat_mode, spotify_device_id FROM playback_state WHERE id = 1",
        [],
        |r| {
            Ok(PlaybackState {
                current_index: r.get::<_, Option<i64>>(0)?.map(|v| v.max(0) as usize),
                position_ms: r.get::<_, i64>(1)?.max(0) as u64,
                volume: r.get(2)?,
                shuffle: r.get::<_, i64>(3)? != 0,
                repeat_mode: RepeatMode::parse(&r.get::<_, String>(4)?),
                spotify_device_id: r.get(5)?,
            })
        },
    )?)
}

pub fn save_state(conn: &Connection, s: &PlaybackState) -> AppResult<()> {
    if !(0.0..=1.0).contains(&s.volume) {
        return Err(AppError::InvalidInput("volume must be between 0 and 1".into()));
    }
    conn.execute(
        "UPDATE playback_state SET current_index = ?1, position_ms = ?2, volume = ?3, shuffle = ?4,
            repeat_mode = ?5, spotify_device_id = ?6, updated_at = ?7 WHERE id = 1",
        params![
            s.current_index.map(|v| v as i64),
            s.position_ms as i64,
            s.volume,
            s.shuffle as i64,
            s.repeat_mode.as_str(),
            s.spotify_device_id,
            now_iso()
        ],
    )?;
    Ok(())
}

/// A queue entry: its track and its place in the unshuffled order.
#[derive(Debug, Clone)]
struct Item {
    id: String,
    key: i64,
}

fn load_items(conn: &Connection) -> AppResult<Vec<Item>> {
    let mut stmt = conn.prepare("SELECT track_id, order_key FROM queue_items ORDER BY position")?;
    let rows = stmt
        .query_map([], |r| Ok(Item { id: r.get(0)?, key: r.get(1)? }))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

pub fn track_ids(conn: &Connection) -> AppResult<Vec<String>> {
    Ok(load_items(conn)?.into_iter().map(|i| i.id).collect())
}

pub fn snapshot(conn: &Connection) -> AppResult<QueueSnapshot> {
    let items = super::library::get_tracks(conn, &track_ids(conn)?)?;
    let mut state = get_state(conn)?;
    if state.current_index.is_some_and(|i| i >= items.len()) {
        state.current_index = if items.is_empty() { None } else { Some(0) };
    }
    Ok(QueueSnapshot { items, state })
}

/// Write the queue. While shuffle is off the unshuffled order is the queue
/// order itself, so every key is reset to its position.
fn write_items(conn: &Connection, items: &[Item], current: Option<usize>) -> AppResult<()> {
    let shuffled = get_state(conn)?.shuffle;
    let tx = conn.unchecked_transaction()?;
    tx.execute("DELETE FROM queue_items", [])?;
    for (i, it) in items.iter().enumerate() {
        tx.execute(
            "INSERT INTO queue_items (position, track_id, order_key) VALUES (?1, ?2, ?3)",
            params![i as i64, it.id, if shuffled { it.key } else { i as i64 }],
        )?;
    }
    tx.execute(
        "UPDATE playback_state SET current_index = ?1, updated_at = ?2 WHERE id = 1",
        params![current.map(|v| v as i64), now_iso()],
    )?;
    tx.commit()?;
    Ok(())
}

fn random_below(n: usize) -> usize {
    (uuid::Uuid::new_v4().as_u128() % n as u128) as usize
}

/// Fisher-Yates shuffle in place.
fn shuffle_items(items: &mut [Item]) {
    for i in (1..items.len()).rev() {
        items.swap(i, random_below(i + 1));
    }
}

/// Replace the queue. `start_index` is the track the user picked; `None`
/// means "play from the top" (or anywhere, when shuffle is on). With shuffle
/// on the picked track plays first and the rest follow in random order.
pub fn replace(conn: &Connection, ids: &[String], start_index: Option<usize>) -> AppResult<QueueSnapshot> {
    let mut items: Vec<Item> = ids.iter().enumerate().map(|(i, id)| Item { id: id.clone(), key: i as i64 }).collect();
    let current = if items.is_empty() {
        None
    } else if get_state(conn)?.shuffle {
        match start_index {
            Some(i) => {
                let last = items.len() - 1;
                items.swap(0, i.min(last));
                shuffle_items(&mut items[1..]);
            }
            None => shuffle_items(&mut items),
        }
        Some(0)
    } else {
        Some(start_index.unwrap_or(0).min(items.len() - 1))
    };
    write_items(conn, &items, current)?;
    conn.execute("UPDATE playback_state SET position_ms = 0 WHERE id = 1", [])?;
    snapshot(conn)
}

/// Append tracks, or insert them right after the current track when `play_next`.
pub fn add(conn: &Connection, new_ids: &[String], play_next: bool) -> AppResult<QueueSnapshot> {
    let mut items = load_items(conn)?;
    let state = get_state(conn)?;
    let current = state.current_index.filter(|i| *i < items.len());
    let n = new_ids.len() as i64;
    if play_next {
        let at = current.map(|i| i + 1).unwrap_or(0);
        // In the unshuffled order they also go right after the current track.
        let first_key = current.map(|i| items[i].key + 1).unwrap_or(0);
        for it in items.iter_mut().filter(|it| it.key >= first_key) {
            it.key += n;
        }
        for (k, id) in new_ids.iter().enumerate() {
            items.insert(at + k, Item { id: id.clone(), key: first_key + k as i64 });
        }
    } else {
        let base = items.iter().map(|i| i.key + 1).max().unwrap_or(0);
        items.extend(new_ids.iter().enumerate().map(|(k, id)| Item { id: id.clone(), key: base + k as i64 }));
    }
    let current = current.or(if items.is_empty() { None } else { Some(0) });
    write_items(conn, &items, current)?;
    snapshot(conn)
}

pub fn remove_at(conn: &Connection, position: usize) -> AppResult<QueueSnapshot> {
    let mut items = load_items(conn)?;
    if position >= items.len() {
        return Err(AppError::InvalidInput(format!("position {position} out of range")));
    }
    items.remove(position);
    let current = get_state(conn)?.current_index.and_then(|c| {
        if items.is_empty() {
            None
        } else if position < c {
            Some(c - 1)
        } else {
            Some(c.min(items.len() - 1))
        }
    });
    write_items(conn, &items, current)?;
    snapshot(conn)
}

pub fn move_item(conn: &Connection, from: usize, to: usize) -> AppResult<QueueSnapshot> {
    let mut items = load_items(conn)?;
    if from >= items.len() || to >= items.len() {
        return Err(AppError::InvalidInput("position out of range".into()));
    }
    let item = items.remove(from);
    items.insert(to, item);
    let current = get_state(conn)?.current_index.map(|c| moved_index(c, from, to));
    write_items(conn, &items, current)?;
    snapshot(conn)
}

/// Where the item at `c` ends up after moving `from` to `to`.
pub fn moved_index(c: usize, from: usize, to: usize) -> usize {
    if c == from {
        to
    } else if from < c && to >= c {
        c - 1
    } else if from > c && to <= c {
        c + 1
    } else {
        c
    }
}

/// Turn shuffle on (shuffles everything after the current track) or off
/// (restores the unshuffled order; the current track keeps playing).
pub fn set_shuffle(conn: &Connection, on: bool) -> AppResult<QueueSnapshot> {
    let mut state = get_state(conn)?;
    let mut items = load_items(conn)?;
    let current = state.current_index.filter(|i| *i < items.len());
    state.shuffle = on;
    save_state(conn, &state)?;
    let current = if on {
        shuffle_items(&mut items[current.map_or(0, |c| c + 1)..]);
        current
    } else {
        let cur_key = current.map(|c| items[c].key);
        items.sort_by_key(|i| i.key);
        cur_key.and_then(|k| items.iter().position(|i| i.key == k))
    };
    write_items(conn, &items, current)?;
    snapshot(conn)
}

/// Shuffle the whole queue again for another round (repeat all + shuffle),
/// never starting with the track that just finished.
pub fn reshuffle_for_new_round(conn: &Connection) -> AppResult<()> {
    let mut items = load_items(conn)?;
    let Some(last) = get_state(conn)?.current_index.and_then(|c| items.get(c)).map(|i| i.id.clone()) else {
        return Ok(());
    };
    shuffle_items(&mut items);
    if items.len() > 1 && items[0].id == last {
        let j = 1 + random_below(items.len() - 1);
        items.swap(0, j);
    }
    write_items(conn, &items, Some(0))
}

pub fn clear(conn: &Connection) -> AppResult<QueueSnapshot> {
    write_items(conn, &[], None)?;
    snapshot(conn)
}

/// Compute the next index given repeat mode. `None` means stop.
pub fn next_index(current: Option<usize>, len: usize, repeat: RepeatMode, user_initiated: bool) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let c = current?;
    if repeat == RepeatMode::One && !user_initiated {
        return Some(c);
    }
    if c + 1 < len {
        Some(c + 1)
    } else if repeat == RepeatMode::All || (repeat == RepeatMode::One && user_initiated) {
        Some(0)
    } else {
        None
    }
}

pub fn previous_index(current: Option<usize>, len: usize, repeat: RepeatMode) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let c = current?;
    if c > 0 {
        Some(c - 1)
    } else if repeat == RepeatMode::All {
        Some(len - 1)
    } else {
        Some(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::library::{tests::sample, upsert_track};
    use crate::db::open_in_memory;
    use crate::model::Source;

    fn three(conn: &Connection) -> Vec<String> {
        vec![
            upsert_track(conn, Source::Local, &sample("/1", "1", "a", "b"), true).unwrap(),
            upsert_track(conn, Source::Spotify, &sample("2", "2", "a", "b"), true).unwrap(),
            upsert_track(conn, Source::Soundcloud, &sample("3", "3", "a", "b"), true).unwrap(),
        ]
    }

    #[test]
    fn queue_persists_and_tracks_current_index() {
        let conn = open_in_memory().unwrap();
        let ids = three(&conn);
        let s = replace(&conn, &ids, Some(1)).unwrap();
        assert_eq!(s.items.len(), 3);
        assert_eq!(s.state.current_index, Some(1));

        // Removing an item before current shifts current back.
        let s = remove_at(&conn, 0).unwrap();
        assert_eq!(s.state.current_index, Some(0));
        assert_eq!(s.items[0].id, ids[1]);

        // play_next inserts right after current.
        let s = add(&conn, &[ids[0].clone()], true).unwrap();
        assert_eq!(s.items.iter().map(|t| t.id.clone()).collect::<Vec<_>>(), vec![ids[1].clone(), ids[0].clone(), ids[2].clone()]);

        let s = move_item(&conn, 0, 2).unwrap();
        assert_eq!(s.state.current_index, Some(2));
        assert_eq!(s.items[2].id, ids[1]);

        let s = clear(&conn).unwrap();
        assert!(s.items.is_empty());
        assert_eq!(s.state.current_index, None);
    }

    fn many(conn: &Connection, n: usize) -> Vec<String> {
        (0..n)
            .map(|i| upsert_track(conn, Source::Local, &sample(&format!("/{i}"), &i.to_string(), "a", "b"), true).unwrap())
            .collect()
    }

    fn order(s: &QueueSnapshot) -> Vec<String> {
        s.items.iter().map(|t| t.id.clone()).collect()
    }

    fn sorted(mut v: Vec<String>) -> Vec<String> {
        v.sort();
        v
    }

    #[test]
    fn shuffle_applies_to_new_queues_and_restores_order() {
        let conn = open_in_memory().unwrap();
        let ids = many(&conn, 30);

        // Shuffle on before anything is playing.
        set_shuffle(&conn, true).unwrap();

        // A new queue from a picked track: that track plays first, the rest are shuffled.
        let s = replace(&conn, &ids, Some(5)).unwrap();
        assert!(s.state.shuffle);
        assert_eq!(s.state.current_index, Some(0));
        assert_eq!(s.items[0].id, ids[5]);
        assert_eq!(sorted(order(&s)), sorted(ids.clone()));
        assert_ne!(order(&s), ids, "30 tracks should not stay in order");

        // "Play" (no picked track) on another playlist is shuffled too, no re-toggle needed.
        let s = replace(&conn, &ids, None).unwrap();
        assert_eq!(sorted(order(&s)), sorted(ids.clone()));
        assert_ne!(order(&s), ids);

        // Play next while shuffled, then turn shuffle off: original order, the
        // current track keeps playing and the play-next track follows it.
        let s = add(&conn, &[ids[0].clone()], true).unwrap();
        let playing = s.items[0].id.clone();
        let s = set_shuffle(&conn, false).unwrap();
        assert!(!s.state.shuffle);
        let pos = ids.iter().position(|i| *i == playing).unwrap();
        assert_eq!(s.items[s.state.current_index.unwrap()].id, playing);
        let mut expected = ids.clone();
        expected.insert(pos + 1, ids[0].clone());
        assert_eq!(order(&s), expected);

        // Shuffle off: new queues play in order from the picked track.
        let s = replace(&conn, &ids, Some(3)).unwrap();
        assert_eq!(order(&s), ids);
        assert_eq!(s.state.current_index, Some(3));

        // Turning it on mid-queue keeps what's already played and the current track.
        let s = set_shuffle(&conn, true).unwrap();
        assert_eq!(order(&s)[..4], ids[..4]);
        assert_eq!(s.state.current_index, Some(3));
        assert_eq!(sorted(order(&s)), sorted(ids.clone()));
    }

    #[test]
    fn reshuffle_for_new_round_never_repeats_last_track_first() {
        let conn = open_in_memory().unwrap();
        let ids = many(&conn, 2);
        set_shuffle(&conn, true).unwrap();
        for _ in 0..20 {
            let s = replace(&conn, &ids, Some(0)).unwrap();
            let mut st = s.state.clone();
            st.current_index = Some(1);
            save_state(&conn, &st).unwrap();
            let last = s.items[1].id.clone();
            reshuffle_for_new_round(&conn).unwrap();
            let s = snapshot(&conn).unwrap();
            assert_ne!(s.items[0].id, last);
            assert_eq!(s.state.current_index, Some(0));
        }
    }

    #[test]
    fn state_roundtrip_and_validation() {
        let conn = open_in_memory().unwrap();
        let st = PlaybackState {
            current_index: Some(0),
            position_ms: 12_345,
            volume: 0.5,
            shuffle: true,
            repeat_mode: RepeatMode::All,
            spotify_device_id: Some("dev".into()),
        };
        save_state(&conn, &st).unwrap();
        assert_eq!(get_state(&conn).unwrap(), st);
        let bad = PlaybackState { volume: 1.5, ..st };
        assert!(save_state(&conn, &bad).is_err());
    }

    #[test]
    fn next_previous_rules() {
        assert_eq!(next_index(Some(0), 3, RepeatMode::Off, false), Some(1));
        assert_eq!(next_index(Some(2), 3, RepeatMode::Off, false), None);
        assert_eq!(next_index(Some(2), 3, RepeatMode::All, false), Some(0));
        assert_eq!(next_index(Some(1), 3, RepeatMode::One, false), Some(1));
        assert_eq!(next_index(Some(1), 3, RepeatMode::One, true), Some(2));
        assert_eq!(next_index(None, 3, RepeatMode::Off, false), None);
        assert_eq!(previous_index(Some(0), 3, RepeatMode::Off), Some(0));
        assert_eq!(previous_index(Some(0), 3, RepeatMode::All), Some(2));
        assert_eq!(previous_index(Some(2), 3, RepeatMode::Off), Some(1));
        assert_eq!(moved_index(1, 0, 2), 0);
        assert_eq!(moved_index(1, 2, 0), 2);
        assert_eq!(moved_index(1, 1, 2), 2);
    }
}
