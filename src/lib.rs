//! Universal Viewer: look inside things without opening them.
//!
//! * **Maps** show their picture right on their slot icon, and a bigger one in the tooltip when
//!   hovered (inventory, chests, creative tabs...). No key needed.
//! * **Shulker boxes** (and any other stack that carries `minecraft:container`) and **bundles**
//!   (`minecraft:bundle_contents`) show their whole contents as a slot grid while Shift is held.
//!   Ctrl locks that grid in place, so the mouse can move over it to read each item.
//!
//! Containers and bundles are read straight from the stack's own components, so the client
//! needs nothing from the server. A map's pixels come from the game's own copy (`map_data`, for
//! every map the server has sent: one carried, held or framed nearby); for a map the client was
//! never sent (one inside a chest or a shulker box), the mod asks the server over a small
//! optional payload, answered when the server runs this mod too. Each map picture is a dynamic
//! texture of its own (`universal_viewer:map/<id>`).

use mod_api::text::{TextContent, TextStyle};
use mod_api::{
    ClientHost, ClientTickPreEvent, DrawContext, Flow, GuiLayerPostEvent, Hooks, HostSide,
    IPayloadContext, Identifier, ItemKey, ItemPart, ItemStack, LevelDimension, PayloadCodec,
    PayloadId, Registrar, RegistrationContext, RenderTooltipGatherComponentsEvent,
    RenderTooltipPreEvent, RightClickBlockEvent, ScreenClosingEvent, ScreenKeyPressedPreEvent,
    ScreenMouseButtonPressedPreEvent, ScreenMouseButtonReleasedPreEvent,
    ScreenRenderBackgroundEvent, ScreenRenderForegroundEvent, ScreenRenderPostEvent, ScreenView,
    Tag, Text, ToClient, ToServer, TooltipComponentDrawEvent, TooltipElement, TooltipImage,
    TooltipImageSource, VarInt,
};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

// ---------------------------------------------------------------------------------------------
// Tunables
// ---------------------------------------------------------------------------------------------

/// A map is always 128 x 128 map pixels.
const MAP_SIZE: usize = 128;
/// GUI pixels one map pixel is drawn as.
const MAP_SCALE: f32 = 1.0;
/// One inventory slot, in GUI pixels.
const SLOT: f32 = 18.0;
/// Slots per row of a container grid.
const COLUMNS: usize = 9;
/// Ticks before a map that is still hovered is asked for again, so a map being explored updates.
const REFRESH_TICKS: u64 = 100;
/// Ticks before a map shown only on its slot icon is asked for again.
const ICON_REFRESH_TICKS: u64 = 400;
/// At most this many map requests go out per tick, on every other tick: ten a second, the most a
/// server running this mod answers for one player (a chest full of maps opens gradually).
const ASKS_PER_TICK: usize = 1;
/// The most map requests a server answers per player per second.
const REPLIES_PER_SECOND: u32 = 10;
/// At most this many map pictures are kept as textures (64 KiB each); the least recently drawn
/// one is freed for a new one.
const MAX_CACHED: usize = 256;
/// Map pictures copied from the game per tick, and textures uploaded per tick (64 KiB each): a
/// screen full of new maps fills in over a few ticks instead of stalling one frame.
const MAP_READS_PER_TICK: usize = 8;
const UPLOADS_PER_TICK: usize = 8;
/// Server ticks a player's reply budget lasts (one second).
const BUDGET_TICKS: u64 = 20;

const TEXT_WHITE: u32 = 0xFFFF_FFFF;

// ---------------------------------------------------------------------------------------------
// Payloads: the client asks for a map, the server answers with its colour ids
// ---------------------------------------------------------------------------------------------

#[derive(Debug, PartialEq, PayloadCodec)]
struct MapRequest {
    id: VarInt,
}

#[derive(Debug, PartialEq, PayloadCodec)]
struct MapData {
    id: VarInt,
    /// Which slice of the picture this is, `0..PARTS`.
    part: VarInt,
    /// `PART_LEN` map colour ids (`base * 4 + shade`), row by row.
    colors: Vec<u8>,
    /// A map pixel is `1 << scale` blocks.
    scale: VarInt,
    /// Locked in a cartography table.
    locked: bool,
}

/// What a map's tooltip says under its picture: its zoom and whether it is locked, per id.
static INFO: Mutex<Option<HashMap<i32, (u8, bool)>>> = Mutex::new(None);

/// Records map `id`'s zoom and lock, from the game's own copy or this mod's server.
fn record_map_info(id: i32, scale: u8, locked: bool) {
    let scale = scale.min(4);
    INFO.lock()
        .unwrap_or_else(|p| p.into_inner())
        .get_or_insert_with(HashMap::new)
        .insert(id, (scale, locked));
}

fn map_info(id: i32) -> Option<(u8, bool)> {
    INFO.lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()?
        .get(&id)
        .copied()
}

/// A payload list holds at most 4096 entries, so a 128x128 map goes in four slices.
const PART_LEN: usize = 4096;
const PARTS: usize = MAP_SIZE * MAP_SIZE / PART_LEN;

/// At most this many maps are asked of the server and not fully answered at once.
const MAX_OUTSTANDING: usize = 16;
/// Ticks a map's answer may take; then its request and any slices so far are dropped.
const ANSWER_TICKS: u64 = 100;

static REQUEST: Mutex<Option<ToServer<MapRequest>>> = Mutex::new(None);
static REPLY: Mutex<Option<ToClient<MapData>>> = Mutex::new(None);

// ---------------------------------------------------------------------------------------------
// Client state
// ---------------------------------------------------------------------------------------------

/// A map whose picture is kept as a texture of its own.
struct CachedMap {
    /// When it was last drawn (slot or tooltip), to pick one to free.
    seen: u64,
    /// Whether its texture exists: a refresh keeps showing the old picture until the new one is
    /// up, instead of falling back to the vanilla icon.
    live: bool,
    /// A hash of its colour ids, so an unchanged refresh uploads nothing.
    hash: u64,
}

#[derive(Default)]
struct Cache {
    /// Client ticks since the game started, a clock for refreshes and time-outs.
    tick: u64,
    maps: HashMap<i32, CachedMap>,
    /// When each map was last asked for.
    requested: HashMap<i32, u64>,
    /// The map whose tooltip was drawn since the last tick.
    hovered: Option<i32>,
    /// Maps drawn on slot icons since the last tick.
    on_slots: HashSet<i32>,
    /// Maps asked of the server whose answer is not complete yet, and when they were asked.
    /// Only these are accepted from the server, at most `MAX_OUTSTANDING`, each for
    /// `ANSWER_TICKS`; cleared when the connection ends.
    outstanding: HashMap<i32, u64>,
    /// Maps still arriving: their colour ids so far and which slices came. Only for
    /// `outstanding` maps, so there are never more than `MAX_OUTSTANDING`.
    partial: HashMap<i32, (Vec<u8>, u8)>,
    /// The game's `map_revision` of each map last copied from its own copy.
    revision: HashMap<i32, u64>,
    /// New pictures (RGBA) waiting for the next tick to reach their textures.
    uploads: HashMap<i32, Vec<u8>>,
    /// Textures to free on the next tick.
    frees: Vec<i32>,
}

impl Cache {
    /// Whether map `id`'s picture is up as a texture.
    fn ready(&self, id: i32) -> bool {
        self.maps.get(&id).is_some_and(|map| map.live)
    }

    /// Records that map `id` is asked of the server at `tick`; false (nothing asked) when
    /// `MAX_OUTSTANDING` answers are already awaited.
    fn ask(&mut self, id: i32, tick: u64) -> bool {
        if !self.outstanding.contains_key(&id) && self.outstanding.len() >= MAX_OUTSTANDING {
            return false;
        }
        self.outstanding.insert(id, tick);
        true
    }

    /// Drops the requests older than `ANSWER_TICKS` at `tick`, with their slices so far.
    fn expire_answers(&mut self, tick: u64) {
        let partial = &mut self.partial;
        self.outstanding.retain(|id, at| {
            let live = tick.saturating_sub(*at) <= ANSWER_TICKS;
            if !live {
                partial.remove(id);
            }
            live
        });
    }

    /// Forgets every request and slice: the connection they belonged to ended.
    fn end_connection(&mut self) {
        self.outstanding.clear();
        self.partial.clear();
    }

    /// Forgets every map picture, so another server's or world's map with the same id never
    /// shows: their textures are freed on the next chance.
    fn forget_maps(&mut self) {
        let live: Vec<i32> = self
            .maps
            .iter()
            .filter(|(_, map)| map.live)
            .map(|(id, _)| *id)
            .collect();
        self.frees.extend(live);
        self.maps.clear();
        self.requested.clear();
        self.revision.clear();
        self.uploads.clear();
    }

    /// Takes one slice of an answer: kept only for a map this client asked for and still awaits.
    /// The whole map's colour ids once its last slice came.
    fn take_slice(&mut self, id: i32, part: usize, slice: &[u8]) -> Option<Vec<u8>> {
        if !self.outstanding.contains_key(&id) || part >= PARTS || slice.len() != PART_LEN {
            return None;
        }
        let (colors, got) = self
            .partial
            .entry(id)
            .or_insert_with(|| (vec![0; MAP_SIZE * MAP_SIZE], 0));
        colors[part * PART_LEN..(part + 1) * PART_LEN].copy_from_slice(slice);
        *got |= 1 << part;
        if *got as usize != (1 << PARTS) - 1 {
            return None;
        }
        self.outstanding.remove(&id);
        self.partial.remove(&id).map(|(colors, _)| colors)
    }

    /// Keeps map `id`'s colour ids as its picture, uploaded on the next tick; frees the least
    /// recently drawn map when `MAX_CACHED` are kept. False when the palette is not known yet
    /// (nothing stored; try again later).
    fn store(&mut self, id: i32, colors: &[u8]) -> bool {
        if colors.len() != MAP_SIZE * MAP_SIZE {
            return false;
        }
        let hash = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            colors.hash(&mut h);
            h.finish()
        };
        if self.maps.get(&id).is_some_and(|map| map.hash == hash) {
            return true;
        }
        let Some(rgba) = to_rgba(colors) else {
            return false;
        };
        if !self.maps.contains_key(&id) && self.maps.len() >= MAX_CACHED {
            let oldest = self
                .maps
                .iter()
                .min_by_key(|(_, m)| m.seen)
                .map(|(id, m)| (*id, m.live));
            if let Some((old, live)) = oldest {
                self.maps.remove(&old);
                self.revision.remove(&old);
                self.uploads.remove(&old);
                if live {
                    self.frees.push(old);
                }
            }
        }
        let seen = self.tick;
        let map = self.maps.entry(id).or_insert(CachedMap {
            seen,
            live: false,
            hash,
        });
        map.hash = hash;
        self.frees.retain(|free| *free != id);
        self.uploads.insert(id, rgba);
        true
    }
}

/// The texture id of map `id`'s picture.
fn texture_name(id: i32) -> String {
    format!("{MOD_ID}:map/{id}")
}

/// Map pictures sample crisp pixels and never wrap round their edge.
fn map_sampler() -> mod_api::DynamicTextureSampler {
    mod_api::DynamicTextureSampler::new(
        mod_api::DynamicTextureFilter::Nearest,
        mod_api::DynamicTextureAddress::ClampToEdge,
    )
}

/// Frees the textures and uploads the pictures the cache queued. Needs a world.
fn flush_textures(host: &mut dyn ClientHost) {
    let (frees, uploads) = with_cache(|cache| {
        // The maps drawn most recently first; the rest wait for the next ticks.
        let mut ids: Vec<i32> = cache.uploads.keys().copied().collect();
        ids.sort_by_key(|id| std::cmp::Reverse(cache.maps.get(id).map_or(0, |m| m.seen)));
        ids.truncate(UPLOADS_PER_TICK);
        let uploads: Vec<(i32, Vec<u8>)> = ids
            .into_iter()
            .filter_map(|id| cache.uploads.remove(&id).map(|rgba| (id, rgba)))
            .collect();
        (std::mem::take(&mut cache.frees), uploads)
    });
    for id in frees {
        if let Ok(name) = Identifier::parse(&texture_name(id)) {
            let _ = host.free_dynamic_texture(&name);
        }
    }
    let size = MAP_SIZE as u32;
    for (id, rgba) in uploads {
        let Ok(name) = Identifier::parse(&texture_name(id)) else {
            continue;
        };
        let was_live = with_cache(|cache| cache.ready(id));
        let done = if was_live {
            host.update_dynamic_texture(&name, size, size, &rgba).is_ok()
        } else {
            match host.create_dynamic_texture_with(&name, size, size, &rgba, map_sampler()) {
                Ok(()) => true,
                // Still there from before (a world left without freeing): take it over.
                Err(mod_api::DynamicTextureError::NameTaken) => {
                    host.update_dynamic_texture(&name, size, size, &rgba).is_ok()
                }
                Err(_) => false,
            }
        };
        with_cache(|cache| {
            if let Some(map) = cache.maps.get_mut(&id) {
                if done {
                    map.live = true;
                } else if !map.live {
                    // Not up: forget it, so it is read or asked for again later.
                    cache.maps.remove(&id);
                    cache.revision.remove(&id);
                }
            } else if done {
                // Freed while waiting: free it again next tick.
                cache.frees.push(id);
            }
        });
    }
}

static CACHE: Mutex<Option<Cache>> = Mutex::new(None);

fn with_cache<R>(f: impl FnOnce(&mut Cache) -> R) -> R {
    let mut guard = CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    f(guard.get_or_insert_with(Cache::default))
}

/// The game's own map colours, RGBA for each of the 256 packed colour ids (`base * 4 + shade`),
/// read once from the game (`map_color_rgba`): the mod ships no Minecraft data.
static PALETTE: std::sync::OnceLock<Vec<[u8; 4]>> = std::sync::OnceLock::new();

/// Reads the game's map palette the first time a world has it.
fn ensure_palette(host: &dyn ClientHost) {
    if PALETTE.get().is_some() {
        return;
    }
    use mod_api::HostBlockStates;
    let states = (host as &dyn mod_api::Host).block_states();
    let table: Option<Vec<[u8; 4]>> = (0..=255u8).map(|p| states.map_color_rgba(p)).collect();
    if let Some(table) = table {
        let _ = PALETTE.set(table);
    }
}

/// `128 * 128` packed colour ids to RGBA, once the game's palette is known.
fn to_rgba(colors: &[u8]) -> Option<Vec<u8>> {
    let palette = PALETTE.get()?;
    let mut out = Vec::with_capacity(colors.len() * 4);
    for &id in colors {
        out.extend_from_slice(&palette[usize::from(id)]);
    }
    Some(out)
}

// ---------------------------------------------------------------------------------------------
// Reading a stack
// ---------------------------------------------------------------------------------------------

/// What a stack has to show.
#[derive(Clone)]
enum View {
    Map(i32),
    Contents(Contents),
}

#[derive(Clone)]
struct Contents {
    columns: usize,
    rows: usize,
    /// Slot index and stack, in grid order.
    slots: Vec<(usize, ItemStack)>,
    /// Total items, for the footer.
    items: u64,
    /// The colour of the shulker box or bundle, `0xRRGGBB`, to tint the panel with.
    color: u32,
    /// What each slot draws, in `slots` order: a stack that holds others (a bundle, or a shulker
    /// box in the remembered ender chest) drawn as its bare item with its fill bar drawn here,
    /// so a frame never hands the game thousands of nested stacks to draw.
    shown: Vec<(ItemStack, Option<f32>)>,
}

/// This mod's own tint for each dye colour, `0xRRGGBB` (picked by eye for the panels, not
/// copied from the game).
const DYES: [(&str, u32); 16] = [
    ("white", 0xF0F0EC),
    ("orange", 0xE8822A),
    ("magenta", 0xC458B8),
    ("light_blue", 0x48ACD6),
    ("yellow", 0xF2CF3E),
    ("lime", 0x84C22A),
    ("pink", 0xEB8FAE),
    ("gray", 0x4C5256),
    ("light_gray", 0x9C9C96),
    ("cyan", 0x22968F),
    ("purple", 0x8A3CB4),
    ("blue", 0x4048A8),
    ("brown", 0x80553A),
    ("green", 0x5F7C20),
    ("red", 0xAD3530),
    ("black", 0x252528),
];
/// An undyed shulker box's purple, and an undyed bundle's leather.
const PLAIN_SHULKER: u32 = 0x97_6997;
const PLAIN_BUNDLE: u32 = 0xA8_6B3C;
/// Anything else that holds items (a chest item with contents, a modded box).
const PLAIN_OTHER: u32 = 0x6E_4C9E;

/// The colour of `item` if it is `minecraft:<dye>_<kind>`, else `plain` when it is
/// `minecraft:<kind>` itself, else `other`.
fn color_of(host: &dyn ClientHost, item: ItemKey, kind: &str, plain: u32, other: u32) -> u32 {
    let is = |id: &str| {
        Identifier::parse(id)
            .ok()
            .and_then(|id| host.item_key(&id))
            .is_some_and(|key| key == item)
    };
    for (dye, rgb) in DYES {
        if is(&format!("minecraft:{dye}_{kind}")) {
            return rgb;
        }
    }
    if is(&format!("minecraft:{kind}")) {
        plain
    } else {
        other
    }
}

/// The stack's component patch as one NBT compound to look entries up in.
fn components(stack: &ItemStack) -> Option<Tag> {
    stack
        .components()
        .map(|patch| Tag::Compound(patch.as_nbt().clone()))
}

fn int(tag: &Tag) -> Option<i32> {
    match tag {
        Tag::Int(v) => Some(*v),
        Tag::Short(v) => Some(i32::from(*v)),
        Tag::Byte(v) => Some(i32::from(*v)),
        _ => None,
    }
}

fn stack_from(host: &dyn ClientHost, tag: &Tag) -> Option<ItemStack> {
    match tag {
        Tag::Compound(compound) => ItemStack::from_nbt(host, compound),
        _ => None,
    }
}

/// A map, or the contents of a container or bundle (or of the ender chest, as last seen);
/// `None` when the stack is neither.
fn view_of(host: &dyn ClientHost, stack: &ItemStack, with_contents: bool) -> Option<View> {
    if with_contents && is_ender_chest(stack) {
        // Read again only when the remembered chest changed (or another world's is meant).
        static ENDER_VIEW: Mutex<Option<(u64, Option<String>, Option<View>)>> = Mutex::new(None);
        let key = (ENDER_GEN.load(Ordering::Relaxed), ender_owner(host));
        let mut guard = ENDER_VIEW.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((generation, owner, view)) = guard.as_ref()
            && *generation == key.0
            && *owner == key.1
        {
            return view.clone();
        }
        let view = view_of_uncached(host, stack, with_contents);
        *guard = Some((key.0, key.1, view.clone()));
        return view;
    }
    // The same stack is shown every frame while hovered: read it once.
    static MEMO: Mutex<Vec<(ItemStack, bool, Option<View>)>> = Mutex::new(Vec::new());
    const MEMO_LEN: usize = 32;
    {
        let mut memo = MEMO.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(at) = memo
            .iter()
            .position(|(s, w, _)| *w == with_contents && s == stack)
        {
            let entry = memo.remove(at);
            let view = entry.2.clone();
            memo.insert(0, entry);
            return view;
        }
    }
    let view = view_of_uncached(host, stack, with_contents);
    let mut memo = MEMO.lock().unwrap_or_else(|p| p.into_inner());
    memo.insert(0, (stack.clone(), with_contents, view.clone()));
    memo.truncate(MEMO_LEN);
    view
}

fn view_of_uncached(host: &dyn ClientHost, stack: &ItemStack, with_contents: bool) -> Option<View> {
    if with_contents && is_ender_chest(stack) {
        let slots = ender_memory(host)?;
        if slots.is_empty() {
            return None;
        }
        let highest = slots.iter().map(|(slot, _)| *slot).max().unwrap_or(0);
        let rows = (highest / COLUMNS + 1).max(3);
        return Some(View::Contents(finish(host, COLUMNS, rows, slots, ENDER_COLOR)));
    }
    let root = components(stack)?;
    if let Some(id) = root.get("minecraft:map_id").and_then(int) {
        return Some(View::Map(id));
    }
    if !with_contents {
        return None;
    }
    if let Some(Tag::List(entries)) = root.get("minecraft:container") {
        let mut slots = Vec::new();
        for (index, entry) in entries.iter().enumerate() {
            let slot = entry
                .get("slot")
                .and_then(int)
                .and_then(|slot| usize::try_from(slot).ok())
                .unwrap_or(index);
            if let Some(stack) = entry.get("item").and_then(|item| stack_from(host, item)) {
                slots.push((slot, stack));
            }
        }
        if slots.is_empty() {
            return None;
        }
        let highest = slots.iter().map(|(slot, _)| *slot).max().unwrap_or(0);
        let rows = (highest / COLUMNS + 1).max(3);
        let color = color_of(
            host,
            stack.item(),
            "shulker_box",
            PLAIN_SHULKER,
            PLAIN_OTHER,
        );
        return Some(View::Contents(finish(host, COLUMNS, rows, slots, color)));
    }
    if let Some(Tag::List(entries)) = root.get("minecraft:bundle_contents") {
        let slots: Vec<(usize, ItemStack)> = entries
            .iter()
            .filter_map(|item| stack_from(host, item))
            .enumerate()
            .collect();
        if slots.is_empty() {
            return None;
        }
        let columns = slots.len().clamp(1, COLUMNS);
        let rows = slots.len().div_ceil(columns);
        let color = color_of(host, stack.item(), "bundle", PLAIN_BUNDLE, PLAIN_BUNDLE);
        return Some(View::Contents(finish(host, columns, rows, slots, color)));
    }
    None
}

fn finish(
    host: &dyn ClientHost,
    columns: usize,
    rows: usize,
    slots: Vec<(usize, ItemStack)>,
    color: u32,
) -> Contents {
    let items = slots.iter().map(|(_, s)| u64::from(s.count())).sum();
    let shown = slots.iter().map(|(_, stack)| shown_of(host, stack)).collect();
    Contents {
        columns,
        rows,
        slots,
        items,
        color,
        shown,
    }
}

/// How a slot draws `stack`: itself, or for a stack holding others its bare item and, for a
/// bundle, how full it is (as the game's own bar shows it).
fn shown_of(host: &dyn ClientHost, stack: &ItemStack) -> (ItemStack, Option<f32>) {
    let Some(root) = components(stack) else {
        return (stack.clone(), None);
    };
    let bundle = match root.get("minecraft:bundle_contents") {
        Some(Tag::List(entries)) => Some(entries),
        _ => None,
    };
    let holds = bundle.is_some_and(|e| !e.is_empty())
        || matches!(root.get("minecraft:container"), Some(Tag::List(e)) if !e.is_empty());
    if !holds {
        return (stack.clone(), None);
    }
    let Some(bare) = ItemStack::new(stack.item(), stack.count()) else {
        return (stack.clone(), None);
    };
    let fill = bundle.map(|entries| {
        let mut weight = 0.0f32;
        for entry in entries.iter() {
            if let Some(inner) = stack_from(host, entry) {
                weight += inner.count() as f32 / max_stack(host, inner.item()) as f32;
            }
        }
        weight.clamp(0.0, 1.0)
    });
    (bare, fill)
}

/// An item's stack size, asked of the game once per item.
fn max_stack(host: &dyn ClientHost, key: ItemKey) -> u32 {
    static SIZES: Mutex<Option<HashMap<ItemKey, u32>>> = Mutex::new(None);
    let mut guard = SIZES.lock().unwrap_or_else(|p| p.into_inner());
    let sizes = guard.get_or_insert_with(HashMap::new);
    *sizes.entry(key).or_insert_with(|| {
        (host as &dyn mod_api::Host)
            .max_stack_size(key)
            .unwrap_or(64)
            .max(1)
    })
}

/// A text component as plain characters, translating keys through the selected language.
fn plain(host: &dyn ClientHost, text: &Text) -> String {
    let mut out = match &text.content {
        TextContent::Literal(literal) => literal.clone(),
        TextContent::Translatable {
            key,
            fallback,
            arguments,
        } => {
            let mut line = host
                .translate(key)
                .or_else(|| fallback.clone())
                .unwrap_or_else(|| key.clone());
            for argument in arguments {
                let value = plain(host, argument);
                if let Some(at) = line.find("%s") {
                    line.replace_range(at..at + 2, &value);
                }
            }
            line
        }
        _ => String::new(),
    };
    for child in &text.children {
        out.push_str(&plain(host, child));
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Drawing
// ---------------------------------------------------------------------------------------------

/// Gray `gray` (one channel, as vanilla's GUI textures use) multiplied by `tint` (`0xRRGGBB`), ARGB.
fn mul(gray: u32, tint: u32) -> u32 {
    let channel = |shift: u32| (((tint >> shift) & 0xFF) * gray / 255) << shift;
    0xFF00_0000 | channel(16) | channel(8) | channel(0)
}

/// A dye colour softened toward white, so even black and gray boxes keep a readable panel.
fn soften(rgb: u32) -> u32 {
    let channel = |shift: u32| {
        let c = ((rgb >> shift) & 0xFF) as f32;
        ((c * 0.7 + 255.0 * 0.3).round() as u32) << shift
    };
    channel(16) | channel(8) | channel(0)
}

/// Inner padding of the vanilla-style panel, as a container screen has.
const PAD: f32 = 7.0;

/// Where a panel of `pw` x `ph` GUI pixels goes beside the cursor, as a tooltip is placed: right
/// of it and a little up, flipped left at the screen's right edge and kept on screen.
fn place(cursor: [f32; 2], screen: [f32; 2], pw: f32, ph: f32) -> [f32; 2] {
    let [cx, cy] = cursor;
    let [sw, sh] = screen;
    let mut x = cx + 12.0;
    if x + pw + 2.0 > sw {
        x = cx - 12.0 - pw;
    }
    x = x.max(2.0);
    let mut y = cy - 12.0;
    if y + ph + 2.0 > sh {
        y = sh - ph - 2.0;
    }
    [x, y.max(2.0)]
}

/// A container-screen panel `[x, y, w, h]` (black outline, light top-left bevel, dark
/// bottom-right bevel, `#C6C6C6` face), all multiplied by `tint`.
fn vanilla_panel(draw: &mut dyn DrawContext, rect: [f32; 4], tint: u32) {
    let [x, y, pw, ph] = rect;
    let black = 0xFF00_0000;
    let (face, light, dark) = (mul(0xC6, tint), mul(0xFF, tint), mul(0x55, tint));
    // Outline with cut corners.
    draw.fill([x + 1.0, y, pw - 2.0, 1.0], black);
    draw.fill([x + 1.0, y + ph - 1.0, pw - 2.0, 1.0], black);
    draw.fill([x, y + 1.0, 1.0, ph - 2.0], black);
    draw.fill([x + pw - 1.0, y + 1.0, 1.0, ph - 2.0], black);
    draw.fill([x + 1.0, y + 1.0, pw - 2.0, ph - 2.0], face);
    // Bevels.
    draw.fill([x + 1.0, y + 1.0, pw - 4.0, 2.0], light);
    draw.fill([x + 1.0, y + 1.0, 2.0, ph - 4.0], light);
    draw.fill([x + 3.0, y + ph - 3.0, pw - 4.0, 2.0], dark);
    draw.fill([x + pw - 3.0, y + 3.0, 2.0, ph - 4.0], dark);
}

/// One sunken inventory slot at `(x, y)`, 18 x 18, tinted.
fn vanilla_slot(draw: &mut dyn DrawContext, x: f32, y: f32, tint: u32) {
    draw.fill([x, y, SLOT, SLOT], mul(0x8B, tint));
    draw.fill([x, y, SLOT - 1.0, 1.0], mul(0x37, tint));
    draw.fill([x, y, 1.0, SLOT - 1.0], mul(0x37, tint));
    draw.fill([x + 1.0, y + SLOT - 1.0, SLOT - 1.0, 1.0], mul(0xFF, tint));
    draw.fill([x + SLOT - 1.0, y + 1.0, 1.0, SLOT - 1.0], mul(0xFF, tint));
}

/// The footer's hint about the Ctrl lock.
fn lock_hint(locked: bool, toggles: bool) -> String {
    let key = key_label(KEY_LOCK);
    match (toggles, locked) {
        (true, false) => format!("{key}: lock"),
        (true, true) => format!("{key}: unlock"),
        (false, false) => format!("Hold {key}: lock"),
        (false, true) => "Locked".to_string(),
    }
}

// ---------------------------------------------------------------------------------------------
// Keys: rebindable on Options > Controls
// ---------------------------------------------------------------------------------------------

const MOD_ID: &str = "universal_viewer";
/// Held over a shulker box or bundle: its contents as a grid.
const KEY_CONTENTS: &str = "show_contents";
/// Held over a shulker box or bundle: its contents as a list.
const KEY_LIST: &str = "show_list";
/// Locks a contents panel in place (held, or pressed with the toggle setting).
const KEY_LOCK: &str = "lock_preview";
const KEYS: [(&str, &str); 3] = [
    (KEY_CONTENTS, "key.keyboard.left.shift"),
    (KEY_LIST, "key.keyboard.left.alt"),
    (KEY_LOCK, "key.keyboard.left.control"),
];

/// Each key's binding as the player set it (key name, modifier bits) and its short label, read
/// once a tick.
#[derive(Clone)]
struct Bound {
    key: String,
    modifiers: mod_api::ClientModifiers,
    label: String,
}
static BOUND: Mutex<Option<HashMap<&'static str, Bound>>> = Mutex::new(None);

/// Reads every key's binding again (Controls may have changed it).
fn refresh_keys(host: &dyn ClientHost) {
    let mut map = HashMap::new();
    for (id, default) in KEYS {
        let (key, modifiers) = host
            .mod_key(MOD_ID, id)
            .unwrap_or_else(|| (default.to_string(), mod_api::ClientModifiers::default()));
        let label = short_label(host, &key);
        map.insert(
            id,
            Bound {
                key,
                modifiers,
                label,
            },
        );
    }
    *BOUND.lock().unwrap_or_else(|p| p.into_inner()) = Some(map);
}

fn bound(id: &str) -> Option<Bound> {
    BOUND
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()?
        .get(id)
        .cloned()
}

/// A key's name for a hint: "Shift", "Ctrl" and "Alt" for either side's modifier, else the name
/// Controls shows.
fn short_label(host: &dyn ClientHost, key: &str) -> String {
    for (end, short) in [("shift", "Shift"), ("control", "Ctrl"), ("alt", "Alt")] {
        if key == format!("key.keyboard.left.{end}") || key == format!("key.keyboard.right.{end}") {
            return short.to_string();
        }
    }
    host.translate(key).unwrap_or_else(|| {
        key.rsplit('.')
            .next()
            .unwrap_or(key)
            .to_ascii_uppercase()
    })
}

/// The hint label of key `id`.
fn key_label(id: &str) -> String {
    bound(id).map_or_else(String::new, |b| b.label)
}

/// The other side's twin of a left or right modifier key, so either Shift works.
fn twin(key: &str) -> Option<String> {
    if let Some(rest) = key.strip_prefix("key.keyboard.left.") {
        Some(format!("key.keyboard.right.{rest}"))
    } else {
        key.strip_prefix("key.keyboard.right.")
            .map(|rest| format!("key.keyboard.left.{rest}"))
    }
}

/// Whether the held modifiers include the binding's own.
fn modifiers_hold(host: &dyn ClientHost, wanted: mod_api::ClientModifiers) -> bool {
    let held = host.modifiers();
    (!wanted.shift() || held.shift())
        && (!wanted.control() || held.control())
        && (!wanted.alt() || held.alt())
}

/// Whether key `id` is held now: its key (or a modifier key's twin) with its modifiers.
fn held(host: &dyn ClientHost, id: &str) -> bool {
    let Some(b) = bound(id) else {
        return false;
    };
    if b.key == "key.keyboard.unknown" {
        return false;
    }
    let down = host.is_key_down(&b.key) || twin(&b.key).is_some_and(|t| host.is_key_down(&t));
    down && modifiers_hold(host, b.modifiers)
}

/// Whether a pressed key is key `id`'s.
fn is_key(host: &dyn ClientHost, id: &str, pressed: &str) -> bool {
    let Some(b) = bound(id) else {
        return false;
    };
    (b.key == pressed || twin(&b.key).is_some_and(|t| t == pressed))
        && modifiers_hold(host, b.modifiers)
}

/// The hint under a shulker box's or bundle's name, with the keys as bound.
fn contents_hint() -> String {
    format!(
        "Hold {} to view contents, {} for a list",
        key_label(KEY_CONTENTS),
        key_label(KEY_LIST)
    )
}

/// Where a contents panel's parts are, in GUI pixels.
#[derive(Clone, Copy)]
struct PanelLayout {
    /// The whole panel, `[x, y, w, h]`.
    rect: [f32; 4],
    /// The top left of the slot grid (the first slot's frame).
    grid: [f32; 2],
}

impl PanelLayout {
    fn contains(&self, point: [f32; 2]) -> bool {
        let [x, y, w, h] = self.rect;
        point[0] >= x && point[0] < x + w && point[1] >= y && point[1] < y + h
    }

    /// The grid cell (row-major index) under `point`, if any.
    fn cell_at(&self, point: [f32; 2], columns: usize, rows: usize) -> Option<usize> {
        let dx = point[0] - self.grid[0];
        let dy = point[1] - self.grid[1];
        if dx < 0.0 || dy < 0.0 {
            return None;
        }
        let (column, row) = ((dx / SLOT) as usize, (dy / SLOT) as usize);
        (column < columns && row < rows).then_some(row * columns + column)
    }
}

/// The size of a contents panel, padding included.
fn panel_size(draw: &dyn DrawContext, title: &str, contents: &Contents) -> [f32; 2] {
    let footer = format!("{} items", contents.items);
    let grid_w = contents.columns as f32 * SLOT;
    let grid_h = contents.rows as f32 * SLOT;
    let footer_w = draw.text_width(&footer) + 8.0 + draw.text_width(&lock_hint(false, false));
    let w = grid_w.max(draw.text_width(title)).max(footer_w);
    let h = 11.0 + grid_h + 11.0;
    [w + PAD * 2.0, h + PAD * 2.0]
}

/// Draws a contents panel with its top left at `at`: the title, the slots (a map's picture on its
/// slot when it is here), the item count and the lock hint.
fn draw_contents_at(
    draw: &mut dyn DrawContext,
    at: [f32; 2],
    title: &str,
    contents: &Contents,
    hint: Option<&str>,
) -> PanelLayout {
    let [pw, ph] = panel_size(draw, title, contents);
    let rect = [at[0], at[1], pw, ph];
    let tint = soften(contents.color);
    vanilla_panel(draw, rect, tint);
    let (x, y, w) = (at[0] + PAD, at[1] + PAD, pw - PAD * 2.0);

    // Vanilla's dark label colour on a light face, white with a shadow on a dark one.
    let (label, shadow) = if dark_face(tint) {
        (TEXT_WHITE, true)
    } else {
        (0xFF40_4040, false)
    };
    draw.text(title, [x, y], label, shadow);

    let grid_w = contents.columns as f32 * SLOT;
    let grid_h = contents.rows as f32 * SLOT;
    let gx = x + ((w - grid_w) / 2.0).floor();
    let gy = y + 11.0;
    for row in 0..contents.rows {
        for column in 0..contents.columns {
            vanilla_slot(
                draw,
                gx + column as f32 * SLOT,
                gy + row as f32 * SLOT,
                tint,
            );
        }
    }
    for ((slot, stack), (shown, fill)) in contents.slots.iter().zip(&contents.shown) {
        let sx = gx + (slot % contents.columns) as f32 * SLOT;
        let sy = gy + (slot / contents.columns) as f32 * SLOT;
        let count = (stack.count() > 1).then(|| stack.count().to_string());
        draw.gui_draw_item_with(shown, [sx + 1.0, sy + 1.0], count.as_deref());
        if let Some(fill) = *fill {
            draw_bundle_bar(draw, [sx + 1.0, sy + 1.0], fill);
        }
        if let Some(id) = map_id_of(stack) {
            draw_slot_map(draw, [sx + 1.0, sy + 1.0], id, stack.count());
        }
    }
    let footer = format!("{} items", contents.items);
    let fy = gy + grid_h + 3.0;
    draw.text(&footer, [x, fy], label, shadow);
    if let Some(hint) = hint {
        let hint_x = x + w - draw.text_width(hint);
        draw.text(hint, [hint_x, fy], label, shadow);
    }
    PanelLayout {
        rect,
        grid: [gx, gy],
    }
}

/// The paper a map is drawn on, under its unexplored (transparent) pixels.
const MAP_PAPER: u32 = 0xFFDD_D0B0;

/// A fixed pseudo-random number for `(a, b)`, so the torn edge never flickers.
fn noise(a: u32, b: u32) -> u32 {
    (a.wrapping_mul(73_856_093) ^ b.wrapping_mul(19_349_663)).wrapping_mul(2_654_435_761) >> 16
}

/// How deep the edge is torn at block `i` along side `side`, 0 to 2 blocks.
fn tear(side: u32, i: u32) -> u32 {
    // Mostly shallow, with some deeper bites.
    match noise(side, i / 2) % 8 {
        0 | 1 => 2,
        2 | 3 | 4 => 1,
        _ => 0,
    }
}

/// The frame's paper and the darker rim along its torn edge.
const FRAME_PAPER: u32 = 0xFFD5_BE93;
const FRAME_RIM: u32 = 0xFF8E_7D5B;

/// Vanilla's frame around a held map: 7 px of `map_background` around the 128 px picture.
const HELD_FRAME: f32 = 7.0;

/// The tooltip map size setting's key; its options, in order: 64, 96 and 128 px (the default),
/// then Off (no picture in a map's tooltip, for another map-preview mod).
const TOOLTIP_MAP_SIZE: &str = "tooltip_map_size";
const TOOLTIP_MAP_SIZES: [f32; 3] = [64.0, 96.0, 128.0];
const TOOLTIP_MAP_OFF: u32 = 3;

/// Whether a map's tooltip shows its picture.
fn tooltip_maps_on(host: &dyn ClientHost) -> bool {
    host.setting_choice(TOOLTIP_MAP_SIZE) != Some(TOOLTIP_MAP_OFF)
}

/// The slot map setting's key: map pictures on slot icons, on (the default) or off. Off, no map
/// is read for a slot at all (not even found by the menu read): only a hovered map's tooltip
/// reads its picture.
const SLOT_MAPS: &str = "slot_maps";

/// The ender chest memory setting's key: on (the default) or off. Off, an opened ender chest is
/// neither read nor kept, and an ender chest item shows no contents and is not searched.
const ENDER_MEMORY: &str = "ender_memory";

/// Whether the ender chest memory is on, read from the setting once a tick.
static ENDER_MEMORY_ON: AtomicBool = AtomicBool::new(true);

fn read_ender_memory(host: &dyn ClientHost) {
    let on = host.setting_choice(ENDER_MEMORY) != Some(1);
    if !ENDER_MEMORY_ON.swap(on, Ordering::Relaxed) || on {
        return;
    }
    // Turned off: forget every remembered chest.
    ENDER.lock().unwrap_or_else(|p| p.into_inner()).take();
    ENDER_GEN.fetch_add(1, Ordering::Relaxed);
}

/// Whether any slot feature is on (marks, slot maps or the search), read once a tick: with none,
/// the per-frame slot drawing is skipped altogether.
static SLOT_WORK: AtomicBool = AtomicBool::new(true);

fn read_slot_work(host: &dyn ClientHost) {
    let on = slot_marks(host) != (false, false)
        || SLOT_MAPS_SHOWN.load(Ordering::Relaxed)
        || host.setting_choice(SEARCH_BOX).unwrap_or(0) == 0;
    SLOT_WORK.store(on, Ordering::Relaxed);
}

/// Whether maps show their picture on their slot icon, read from the setting once a tick.
static SLOT_MAPS_SHOWN: AtomicBool = AtomicBool::new(true);

fn read_slot_maps(host: &dyn ClientHost, tick: u64) {
    let on = host.setting_choice(SLOT_MAPS) != Some(1);
    if SLOT_MAPS_SHOWN.swap(on, Ordering::Relaxed) != on {
        // Read the menu again, so its map marks come or go at once.
        rescan_soon(tick);
    }
}

/// The tooltip map's picture side and its frame width, the frame scaled with the picture.
fn tooltip_map_dims(host: &dyn ClientHost) -> (f32, f32) {
    let image = host
        .setting_choice(TOOLTIP_MAP_SIZE)
        .and_then(|i| TOOLTIP_MAP_SIZES.get(i as usize).copied())
        .unwrap_or(MAP_SIZE as f32 * MAP_SCALE);
    (image, HELD_FRAME * image / MAP_SIZE as f32)
}
const MAP_BACKGROUND: &str = "map/map_background";

/// Gray tooltip lines this mod adds.
const LORE_GRAY: u32 = 0xAAAA_AAFF;

/// Puts map `id`'s picture into its tooltip, under the name, as an image component the game lays
/// out with every other line (vanilla's, a server's lore and prices, other mods'), and adds its
/// zoom and lock under vanilla's id line.
fn add_map_to_tooltip(
    host: &dyn ClientHost,
    event: &mut RenderTooltipGatherComponentsEvent<'_>,
    id: i32,
) {
    if !tooltip_maps_on(host) {
        return;
    }
    let ready = with_cache(|cache| {
        cache.hovered = Some(id);
        cache.ready(id)
    });
    if !ready {
        return;
    }
    let (side, rim) = tooltip_map_dims(host);
    let outer = side + rim * 2.0;
    let image = TooltipElement::Image(TooltipImage {
        source: TooltipImageSource::ItemPart(event.stack.clone()),
        size: [outer, outer + 4.0],
    });
    let at = 1.min(event.elements.len());
    event.elements.insert(at, image);

    let Some((scale, locked)) = map_info(id) else {
        return;
    };
    let lines: Vec<String> = event
        .elements
        .iter()
        .map(|element| match element {
            TooltipElement::Text(text, _) => plain(host, text),
            TooltipElement::Image(_) => String::new(),
        })
        .collect();
    let locked_word = host
        .translate("filled_map.locked")
        .unwrap_or_else(|| "Locked".to_string());
    let id_text = format!("#{id}");
    // Under vanilla's "Id #n" (and its "Locked"), else right under the picture.
    let mut after = lines
        .iter()
        .position(|line| line.contains(&id_text))
        .map_or(at + 1, |i| i + 1);
    let has_locked = lines.iter().any(|line| line.trim() == locked_word);
    if has_locked
        && lines
            .get(after)
            .is_some_and(|line| line.trim() == locked_word)
    {
        after += 1;
    }
    let mut extra = vec![format!("Scale 1:{}", 1u32 << scale)];
    if !locked {
        extra.push("Unlocked".to_string());
    } else if !has_locked {
        extra.push(locked_word);
    }
    for (i, line) in extra.into_iter().enumerate() {
        let at = (after + i).min(event.elements.len());
        event
            .elements
            .insert(at, TooltipElement::Text(Text::literal(line), LORE_GRAY));
    }
}

/// Draws the held-map frame and the picture of the map in `stack` with its top left at `origin`.
fn draw_framed_map(
    host: &dyn ClientHost,
    draw: &mut dyn DrawContext,
    origin: [f32; 2],
    id: i32,
) {
    let (image, rim) = tooltip_map_dims(host);
    let outer = image + rim * 2.0;
    let [fx, fy] = origin;
    // The game's own `map_background` (so a resource pack's shows too), else a drawn one.
    let frame = Identifier::parse("minecraft:map/map_background")
        .ok()
        .and_then(|sprite| host.gui_sprite(&sprite));
    let drawn = frame.is_some_and(|region| {
        let [sw, sh] = region.size;
        draw.sprite(
            MAP_BACKGROUND,
            [0.0, 0.0, sw as f32, sh as f32],
            [fx, fy, outer, outer],
            None,
        )
    });
    if !drawn {
        draw_torn_frame(draw, fx, fy, outer);
    }
    let (ix, iy) = (fx + rim, fy + rim);
    let size = MAP_SIZE as f32;
    draw.sprite(
        &texture_name(id),
        [0.0, 0.0, size, size],
        [ix, iy, image, image],
        None,
    );
}

/// A sheet of paper with torn edges, `size` square, for when the game has no `map_background`.
fn draw_torn_frame(draw: &mut dyn DrawContext, fx: f32, fy: f32, size: f32) {
    let blocks = (size / 2.0) as u32;
    let last = blocks - 1;
    for by in 0..blocks {
        for bx in 0..blocks {
            let sides = [
                (0, bx, by),
                (1, bx, last - by),
                (2, by, bx),
                (3, by, last - bx),
            ];
            let mut color = FRAME_PAPER;
            for (side, along, depth) in sides {
                let torn = tear(side, along);
                if depth < torn {
                    color = 0;
                    break;
                }
                if depth == torn {
                    color = FRAME_RIM;
                }
            }
            if color != 0 {
                draw.fill(
                    [fx + bx as f32 * 2.0, fy + by as f32 * 2.0, 2.0, 2.0],
                    color,
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Map pictures on slots, drawn once a frame per screen (not per item)
// ---------------------------------------------------------------------------------------------
//
// An `item_decorations` part would be called for every item icon drawn, and the game converts
// each of those stacks (a full shulker box's 27 items included) to hand it over, every frame.
// So the open menu's slots are read a few times a second instead, and the maps among them drawn
// from the screen's foreground hook and the hotbar layer.

/// `minecraft:filled_map`, resolved at registration.
static FILLED_MAP: OnceLock<ItemKey> = OnceLock::new();

/// The map id of a filled map stack.
fn map_id_of(stack: &ItemStack) -> Option<i32> {
    if Some(&stack.item()) != FILLED_MAP.get() {
        return None;
    }
    components(stack)?.get("minecraft:map_id").and_then(int)
}

/// Draws map `id`'s picture over a 16 x 16 icon at `at`, then the stack count back on top, once
/// the picture is here; asks for it otherwise. True when drawn.
fn draw_slot_map(draw: &mut dyn DrawContext, at: [f32; 2], id: i32, count: u32) -> bool {
    if !SLOT_MAPS_SHOWN.load(Ordering::Relaxed) {
        return false;
    }
    let ready = with_cache(|cache| {
        cache.on_slots.insert(id);
        cache.ready(id)
    });
    if !ready {
        return false;
    }
    let [x, y] = at;
    let size = MAP_SIZE as f32;
    draw.fill([x, y, 16.0, 16.0], MAP_PAPER);
    draw.sprite(&texture_name(id), [0.0, 0.0, size, size], [x, y, 16.0, 16.0], None);
    if count > 1 {
        let text = count.to_string();
        let width = draw.text_width(&text);
        draw.text(&text, [x + 17.0 - width, y + 9.0], TEXT_WHITE, true);
    }
    true
}

/// What the scan found in one slot: a map, or a shulker box or bundle with something inside.
#[derive(Clone, Copy, PartialEq)]
enum Mark {
    /// Map id and stack count.
    Map(i32, u32),
    Holder(Holder),
}

/// A shulker box's or bundle's slot marks: how full it is and what it holds most of.
#[derive(Clone, Copy, PartialEq)]
struct Holder {
    /// 0 to 1, by the room each stack takes (a 16-stack item takes four times a 64-stack one's).
    /// None for a bundle: the game draws a bundle's own fill bar.
    fill: Option<f32>,
    /// The item it holds the most of, by count.
    top: Option<ItemKey>,
}

/// The marked slots of the open menu (the player's inventory when none is).
#[derive(Clone, Default)]
struct Scan {
    menu_slots: usize,
    marks: Vec<(usize, Mark)>,
    /// Slots matching the search; None when nothing is searched.
    hits: Option<std::collections::BTreeSet<usize>>,
}

/// Every shulker box and bundle item, resolved at registration: only these are read for marks.
static SHULKERS: OnceLock<HashSet<ItemKey>> = OnceLock::new();
static BUNDLES: OnceLock<HashSet<ItemKey>> = OnceLock::new();

/// Slots a shulker box holds.
const SHULKER_SLOTS: f32 = 27.0;

/// The slot marks setting: which of the fill bar and the top item a shulker box or bundle shows.
const SLOT_MARKS: &str = "slot_marks";

/// (bar, icon) for the slot marks setting.
fn slot_marks(host: &dyn ClientHost) -> (bool, bool) {
    match host.setting_choice(SLOT_MARKS).unwrap_or(0) {
        1 => (true, false),
        2 => (false, true),
        3 => (false, false),
        _ => (true, true),
    }
}

/// The slot marks of a shulker box or bundle stack; None for anything else, or an empty one.
fn holder_of(host: &dyn ClientHost, stack: &ItemStack) -> Option<Holder> {
    let item = stack.item();
    let shulker = SHULKERS.get().is_some_and(|set| set.contains(&item));
    let bundle = BUNDLES.get().is_some_and(|set| set.contains(&item));
    if !shulker && !bundle {
        return None;
    }
    let Some(View::Contents(contents)) = view_of(host, stack, true) else {
        return None;
    };
    let mut room = 0.0f32;
    let mut totals: Vec<(ItemKey, u64)> = Vec::new();
    for (_, inner) in &contents.slots {
        let key = inner.item();
        let max = max_stack(host, key);
        room += inner.count() as f32 / max as f32;
        match totals.iter_mut().find(|(k, _)| *k == key) {
            Some((_, total)) => *total += u64::from(inner.count()),
            None => totals.push((key, u64::from(inner.count()))),
        }
    }
    let top = totals
        .iter()
        .max_by_key(|(_, total)| *total)
        .map(|(key, _)| *key);
    Some(Holder {
        fill: shulker.then(|| (room / SHULKER_SLOTS).clamp(0.0, 1.0)),
        top,
    })
}

/// Fill bar colours (this mod's own): filling, and full.
const BAR_FILLING: u32 = 0xFF70_86FF;
const BAR_FULL: u32 = 0xFFFF_5555;

/// Draws a shulker box's or bundle's marks over its 16 x 16 icon at `at`.
fn draw_holder(draw: &mut dyn DrawContext, at: [f32; 2], holder: Holder, marks: (bool, bool)) {
    let [x, y] = at;
    let (bar, icon) = marks;
    if icon && let Some(top) = holder.top {
        draw.item(top, [x, y], 8.0);
    }
    if bar && let Some(fill) = holder.fill {
        let width = (13.0 * fill).round().max(if fill > 0.0 { 1.0 } else { 0.0 });
        let color = if fill >= 0.999 { BAR_FULL } else { BAR_FILLING };
        draw.fill([x + 2.0, y + 13.0, 13.0, 2.0], 0xFF00_0000);
        draw.fill([x + 2.0, y + 13.0, width, 1.0], color);
    }
}

/// A bundle's fill bar over its icon at `at`, as the game draws it: 1 + 12 px per full share,
/// red once full.
fn draw_bundle_bar(draw: &mut dyn DrawContext, at: [f32; 2], fill: f32) {
    if fill <= 0.0 {
        return;
    }
    let [x, y] = at;
    let width = (1.0 + 12.0 * fill).min(13.0).round();
    let color = if fill >= 0.999 { BAR_FULL } else { BAR_FILLING };
    draw.fill([x + 2.0, y + 13.0, 13.0, 2.0], 0xFF00_0000);
    draw.fill([x + 2.0, y + 13.0, width, 1.0], color);
}

/// Draws one slot's mark at `at`; true when something was drawn.
fn draw_mark(draw: &mut dyn DrawContext, at: [f32; 2], mark: Mark, marks: (bool, bool)) -> bool {
    match mark {
        Mark::Map(id, count) => draw_slot_map(draw, at, id, count),
        Mark::Holder(holder) => {
            draw_holder(draw, at, holder, marks);
            marks.0 || marks.1
        }
    }
}

/// The menu read a few slots a tick, round and round, so no tick reads the whole of a menu full
/// of shulker boxes at once.
struct ScanState {
    menu_slots: usize,
    cursor: usize,
    found: std::collections::BTreeMap<usize, Mark>,
    /// Slots matching the search, and the search they were matched against.
    hits: std::collections::BTreeSet<usize>,
    searched: String,
    /// Whether the last tick saw a screen open.
    screen_open: bool,
    /// The menu's synchronized state id when last read: the server changed a slot when it moves.
    state_id: Option<i32>,
    /// Slots still to read in the current pass over the whole menu.
    pending: usize,
    /// The stacks read, by slot, so the remembered ender chest needs no second read.
    stacks: std::collections::BTreeMap<usize, ItemStack>,
    /// Bumped whenever a read slot holds something else than before.
    generation: u64,
    /// Slots whose stack is still to be checked against the search (read from `stacks`).
    search_todo: std::collections::BTreeSet<usize>,
}

static SCAN: Mutex<Option<ScanState>> = Mutex::new(None);
/// The tick to read the whole menu at (0: none pending), set by clicks and keys.
static RESCAN_AT: AtomicU64 = AtomicU64::new(0);
/// The tick a screen last drew its foreground.
static SCREEN_SEEN: AtomicU64 = AtomicU64::new(0);
/// Slots read per tick while a pass over the whole menu is under way: a stack is copied whole
/// into the mod, so a box full of bundles of maps is thousands of stacks; a pass is spread over
/// a few ticks instead of landing on one.
const SLOTS_PER_TICK: usize = 9;
/// Slots checked against the search per tick.
const SEARCH_SLOTS_PER_TICK: usize = 3;
/// With nothing changed (same state id), one slot is read every this many ticks, a safety net
/// for a change the state id misses (creative mode).
const IDLE_READ_EVERY: u64 = 10;

fn local_menu(host: &dyn ClientHost) -> Option<mod_api::MenuRef> {
    let player = host.local_player()?;
    player.container_menu(host as &dyn mod_api::Host)
}

/// One tick of reading: a few slots, or all of them right after a click or a screen opening.
/// With no screen open only the hotbar is read, the one place maps show then.
fn scan_step(host: &dyn ClientHost, tick: u64) {
    let Some(menu) = local_menu(host) else {
        *SCAN.lock().unwrap_or_else(|p| p.into_inner()) = None;
        return;
    };
    let read = host as &dyn mod_api::Host;
    let Some(menu_slots) = menu.slot_count(read) else {
        return;
    };
    let holders = slot_marks(host) != (false, false);
    let screen_open = tick.saturating_sub(SCREEN_SEEN.load(Ordering::Relaxed)) <= 2;
    let rescan_at = RESCAN_AT.load(Ordering::Relaxed);
    let mut whole = rescan_at != 0 && tick >= rescan_at;
    if whole {
        RESCAN_AT.store(0, Ordering::Relaxed);
    }
    let mut guard = SCAN.lock().unwrap_or_else(|p| p.into_inner());
    let state = guard.get_or_insert_with(|| ScanState {
        menu_slots: usize::MAX,
        cursor: 0,
        found: Default::default(),
        hits: Default::default(),
        searched: String::new(),
        screen_open,
        state_id: None,
        pending: 0,
        stacks: Default::default(),
        generation: 0,
        search_todo: Default::default(),
    });
    // The server changed a slot: read the menu again (a click is read again on its own).
    let state_id = menu.state_id(read);
    if state_id != state.state_id {
        state.state_id = state_id;
        whole = true;
    }
    if state.menu_slots != menu_slots {
        state.menu_slots = menu_slots;
        state.cursor = 0;
        state.found.clear();
        state.stacks.clear();
        whole = true;
    }
    if screen_open && !state.screen_open {
        whole = true;
    }
    // A hidden search field searches nothing, whatever it held before.
    let search_on = host.setting_choice(SEARCH_BOX).unwrap_or(0) == 0;
    let query = if search_on { current_query() } else { String::new() };
    if query != state.searched {
        // A new search checks the stacks already read: no slot is read again for it.
        state.searched = query.clone();
        state.hits.clear();
        state.search_todo = state.stacks.keys().copied().collect();
    }
    let searching = screen_open && !query.is_empty();
    state.screen_open = screen_open;
    // The player's inventory menu holds the hotbar at 36..45; any other menu ends with it.
    let hotbar_from = if menu_slots == 46 {
        36
    } else {
        menu_slots.saturating_sub(9)
    };
    let range = if screen_open {
        0..menu_slots
    } else {
        hotbar_from..(hotbar_from + 9).min(menu_slots)
    };
    let len = range.len();
    if len == 0 {
        return;
    }
    // Nothing turned on needs the slots (no marks, no slot maps, no search, no ender chest to
    // remember): read none of them.
    let ender_open = ENDER_MEMORY_ON.load(Ordering::Relaxed)
        && tick.saturating_sub(ENDER_SEEN.load(Ordering::Relaxed)) <= 2;
    let slot_maps = SLOT_MAPS_SHOWN.load(Ordering::Relaxed);
    if !holders && !slot_maps && !searching && !ender_open {
        state.found.clear();
        state.hits.clear();
        state.stacks.clear();
        state.search_todo.clear();
        state.pending = 0;
        // Read again from the start once something needs it.
        state.state_id = None;
        return;
    }
    if whole {
        state.pending = len;
    }
    let budget = if state.pending > 0 {
        let take = SLOTS_PER_TICK.min(state.pending);
        state.pending -= take;
        take
    } else if tick % IDLE_READ_EVERY == 0 {
        1
    } else {
        0
    };
    for _ in 0..budget {
        let slot = range.start + state.cursor % len;
        state.cursor = (state.cursor + 1) % len;
        let stack = match menu.slot(read, slot) {
            Some(Some(stack)) => Some(stack),
            _ => None,
        };
        let changed = match &stack {
            Some(stack) => state.stacks.get(&slot) != Some(stack),
            None => state.stacks.contains_key(&slot),
        };
        if changed {
            state.generation += 1;
            match &stack {
                Some(stack) => {
                    state.stacks.insert(slot, stack.clone());
                }
                None => {
                    state.stacks.remove(&slot);
                }
            }
        }
        if changed || stack.is_none() {
            state.hits.remove(&slot);
            if stack.is_some() {
                state.search_todo.insert(slot);
            }
        }
        match stack {
            Some(stack) => {
                let slot_maps = SLOT_MAPS_SHOWN.load(Ordering::Relaxed);
                let mark = match map_id_of(&stack).filter(|_| slot_maps) {
                    Some(id) => Some(Mark::Map(id, stack.count())),
                    None if holders => holder_of(host, &stack).map(Mark::Holder),
                    None => None,
                };
                match mark {
                    Some(mark) => {
                        state.found.insert(slot, mark);
                    }
                    None => {
                        state.found.remove(&slot);
                    }
                }
            }
            None => {
                state.found.remove(&slot);
            }
        }
    }
    // The search, a few slots a tick: a box of bundles is thousands of names to look at.
    if searching {
        let mut done = 0;
        NAMES_LOOKED.store(0, Ordering::Relaxed);
        while done < SEARCH_SLOTS_PER_TICK
            && NAMES_LOOKED.load(Ordering::Relaxed) < NAMES_PER_TICK
        {
            let Some(slot) = state.search_todo.pop_first() else {
                break;
            };
            let Some(stack) = state.stacks.get(&slot) else {
                continue;
            };
            if matches_search(host, stack, &query) {
                state.hits.insert(slot);
            } else {
                state.hits.remove(&slot);
            }
            done += 1;
        }
    }
}

/// Reads the menu again soon: now, and once more after the server's slot update.
fn rescan_soon(tick: u64) {
    RESCAN_AT.store(tick + 3, Ordering::Relaxed);
}

fn current_scan() -> Option<Scan> {
    let guard = SCAN.lock().unwrap_or_else(|p| p.into_inner());
    let state = guard.as_ref()?;
    Some(Scan {
        menu_slots: state.menu_slots,
        marks: state.found.iter().map(|(slot, mark)| (*slot, *mark)).collect(),
        hits: (!state.searched.is_empty()).then(|| state.hits.clone()),
    })
}

// ---------------------------------------------------------------------------------------------
// Ctrl lock: a contents panel that stays put while the mouse reads it
// ---------------------------------------------------------------------------------------------

/// A locked contents panel.
struct Locked {
    title: String,
    contents: Contents,
    at: [f32; 2],
    /// The screen it was locked on; another screen unlocks it.
    screen: String,
    menu: Option<String>,
    /// Where it was last drawn.
    layout: Option<PanelLayout>,
}

/// The contents panel drawn last, which Ctrl locks.
struct Candidate {
    tick: u64,
    title: String,
    contents: Contents,
    at: [f32; 2],
}

static LOCK: Mutex<Option<Locked>> = Mutex::new(None);
static CANDIDATE: Mutex<Option<Candidate>> = Mutex::new(None);
/// A mouse press over the locked panel was eaten, so its release is too.
static PRESS_EATEN: AtomicBool = AtomicBool::new(false);

/// The locked panel's rectangle, when one is locked and drawn.
fn locked_rect() -> Option<PanelLayout> {
    LOCK.lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()?
        .layout
}

fn unlock() {
    *LOCK.lock().unwrap_or_else(|p| p.into_inner()) = None;
}

/// The lock setting's key; its options, in order: hold Ctrl (the default), or press it to lock
/// and again to unlock.
const LOCK_MODE: &str = "lock_mode";

/// Whether Ctrl toggles the lock (else the lock lasts while Ctrl is held).
fn lock_toggles(host: &dyn ClientHost) -> bool {
    host.setting_choice(LOCK_MODE) == Some(1)
}

/// A text component stored as NBT (a string, or a compound as JSON describes one) as `Text`.
fn text_from_tag(host: &dyn ClientHost, tag: &Tag) -> Option<Text> {
    match tag {
        Tag::String(text) => Some(Text::literal(text.to_string_lossy())),
        Tag::Compound(_) | Tag::List(_) => host.text_from_json(&tag_json(tag)).ok().flatten(),
        _ => None,
    }
}

/// An NBT tag written as JSON: what a text component's NBT form says, in its JSON form.
fn tag_json(tag: &Tag) -> String {
    fn quote(text: &str, out: &mut String) {
        out.push('"');
        for c in text.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                c => out.push(c),
            }
        }
        out.push('"');
    }
    fn write(tag: &Tag, out: &mut String) {
        match tag {
            Tag::String(text) => quote(&text.to_string_lossy(), out),
            // Text components keep their flags (bold, italic...) as bytes.
            Tag::Byte(v) => out.push_str(if *v != 0 { "true" } else { "false" }),
            Tag::Short(v) => out.push_str(&v.to_string()),
            Tag::Int(v) => out.push_str(&v.to_string()),
            Tag::Long(v) => out.push_str(&v.to_string()),
            Tag::Float(bits) => out.push_str(&f32::from_bits(*bits).to_string()),
            Tag::Double(bits) => out.push_str(&f64::from_bits(*bits).to_string()),
            Tag::Compound(map) => {
                out.push('{');
                for (i, (key, value)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    quote(&key.to_string_lossy(), out);
                    out.push(':');
                    write(value, out);
                }
                out.push('}');
            }
            Tag::List(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write(item, out);
                }
                out.push(']');
            }
            Tag::IntArray(items) => {
                let list: Vec<String> = items.iter().map(i32::to_string).collect();
                out.push_str(&format!("[{}]", list.join(",")));
            }
            _ => out.push_str("null"),
        }
    }
    let mut out = String::new();
    write(tag, &mut out);
    out
}

/// `text` under a parent of colour `color` (a name or `#RRGGBB`), italic when asked: its own style
/// wins where it sets one.
fn styled(text: Text, color: &str, italic: bool) -> Text {
    let mut style = TextStyle::default();
    style.color = Some(color.to_string());
    if italic {
        style.italic = Some(true);
    }
    Text::literal("").with_style(style).append(text)
}

/// The tooltip lines of an item inside a locked panel: its name, enchantments, map id, lore, and
/// the Shift hint for something that holds items.
fn item_lines(host: &dyn ClientHost, stack: &ItemStack) -> Vec<Text> {
    let root = components(stack).unwrap_or(Tag::Compound(Default::default()));
    let mut lines = Vec::new();
    let name = root
        .get("minecraft:custom_name")
        .and_then(|tag| text_from_tag(host, tag))
        .map(|name| styled(name, "white", true))
        .unwrap_or_else(|| Text::literal(host.hover_name(stack)));
    lines.push(name);
    for key in ["minecraft:enchantments", "minecraft:stored_enchantments"] {
        let Some(enchantments) = root.get(key) else {
            continue;
        };
        let levels = enchantments.get("levels").unwrap_or(enchantments);
        let Tag::Compound(levels) = levels else {
            continue;
        };
        for (id, level) in levels {
            let id = id.to_string_lossy();
            let Some(level) = int(level) else {
                continue;
            };
            let (namespace, path) = id.split_once(':').unwrap_or(("minecraft", id.as_str()));
            let name = host
                .translate(&format!("enchantment.{namespace}.{path}"))
                .unwrap_or_else(|| path.replace('_', " "));
            let line = if level > 1 {
                let roman = host
                    .translate(&format!("enchantment.level.{level}"))
                    .unwrap_or_else(|| level.to_string());
                format!("{name} {roman}")
            } else {
                name
            };
            let color = if path.contains("curse") {
                "red"
            } else {
                "gray"
            };
            lines.push(styled(Text::literal(line), color, false));
        }
    }
    if let Some(id) = root.get("minecraft:map_id").and_then(int) {
        lines.push(styled(Text::literal(format!("Map #{id}")), "gray", false));
        // A server sends a map's picture only for a map the player carries or sees framed.
        lines.push(styled(
            Text::literal("Picture not loaded: carry this map once"),
            "dark_gray",
            true,
        ));
    }
    if let Some(Tag::List(lore)) = root.get("minecraft:lore") {
        for line in lore {
            if let Some(line) = text_from_tag(host, line) {
                lines.push(styled(line, "dark_purple", true));
            }
        }
    }
    if matches!(view_of(host, stack, true), Some(View::Contents(_))) {
        lines.push(styled(Text::literal(contents_hint()), "#FF5555", false));
    }
    lines
}

/// Rows a contents list shows before "and N more".
const LIST_ROWS: usize = 12;

/// A shulker box's or bundle's contents as a list: one row per kind of item (same item and name),
/// largest count first, with its icon and total.
fn draw_summary(
    host: &dyn ClientHost,
    draw: &mut dyn DrawContext,
    cursor: [f32; 2],
    screen: [f32; 2],
    title: &str,
    contents: &Contents,
) {
    let mut rows: Vec<(ItemStack, String, u64)> = Vec::new();
    for (_, stack) in &contents.slots {
        let name = host.hover_name(stack);
        let count = u64::from(stack.count());
        match rows
            .iter_mut()
            .find(|(s, n, _)| s.item() == stack.item() && *n == name)
        {
            Some((_, _, total)) => *total += count,
            None => rows.push((stack.clone(), name, count)),
        }
    }
    rows.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.1.cmp(&b.1)));
    let more = rows.len().saturating_sub(LIST_ROWS);
    rows.truncate(LIST_ROWS);
    let lines: Vec<(String, String)> = rows
        .iter()
        .map(|(_, name, total)| (format!("{total}"), name.clone()))
        .collect();
    let used = contents.slots.len();
    let footer = if contents.columns == COLUMNS {
        format!("{} items, {used}/{} slots", contents.items, contents.columns * contents.rows)
    } else {
        format!("{} items", contents.items)
    };
    let more_line = (more > 0).then(|| format!("and {more} more"));
    let count_w = lines
        .iter()
        .map(|(count, _)| draw.text_width(count))
        .fold(0.0, f32::max);
    let row_w = lines
        .iter()
        .map(|(_, name)| 18.0 + count_w + 6.0 + draw.text_width(name))
        .fold(0.0, f32::max);
    let w = row_w
        .max(draw.text_width(title))
        .max(draw.text_width(&footer))
        .max(more_line.as_deref().map_or(0.0, |m| draw.text_width(m)));
    const ROW: f32 = 18.0;
    let h = 12.0
        + lines.len() as f32 * ROW
        + more_line.as_ref().map_or(0.0, |_| 10.0)
        + 2.0
        + 10.0;
    let [x, y] = place(cursor, screen, w + 8.0, h + 8.0);
    let (x, y) = (x + 4.0, y + 4.0);
    tooltip_box(draw, [x, y, w, h]);
    draw.text(title, [x, y], TEXT_WHITE, true);
    let mut ly = y + 12.0;
    for ((stack, _, _), (count, name)) in rows.iter().zip(&lines) {
        draw.item_stack(stack, [x, ly], 16.0);
        let cw = draw.text_width(count);
        draw.text(count, [x + 18.0 + count_w - cw, ly + 4.0], 0xFFFF_FF55, true);
        draw.text(name, [x + 18.0 + count_w + 6.0, ly + 4.0], TEXT_WHITE, true);
        ly += ROW;
    }
    if let Some(more) = &more_line {
        draw.text(more, [x, ly], LIST_GRAY, true);
        ly += 10.0;
    }
    draw.text(&footer, [x, ly + 2.0], LIST_GRAY, true);
}

/// Gray text in a contents list.
const LIST_GRAY: u32 = 0xFFAA_AAAA;

/// Vanilla's tooltip colours, for a map shown from a locked panel.
const TIP_BACKGROUND: u32 = 0xF010_0010;
const TIP_TOP: u32 = 0xF050_00FF;
const TIP_BOTTOM: u32 = 0xF028_007F;

/// A vanilla tooltip box around content `[x, y, w, h]`.
fn tooltip_box(draw: &mut dyn DrawContext, rect: [f32; 4]) {
    let [x, y, w, h] = rect;
    draw.fill([x - 3.0, y - 4.0, w + 6.0, h + 8.0], TIP_BACKGROUND);
    draw.fill([x - 3.0, y - 4.0, w + 6.0, 1.0], TIP_TOP);
    draw.fill([x - 3.0, y + h + 3.0, w + 6.0, 1.0], TIP_BOTTOM);
    draw.fill_gradient([x - 3.0, y - 3.0, 1.0, h + 6.0], TIP_TOP, TIP_BOTTOM);
    draw.fill_gradient([x + w + 2.0, y - 3.0, 1.0, h + 6.0], TIP_TOP, TIP_BOTTOM);
}

/// What hovering `stack` in a locked panel shows at `mouse`: its own contents panel (with Shift),
/// its map picture, or its tooltip.
fn show_inner(
    host: &dyn ClientHost,
    draw: &mut dyn DrawContext,
    stack: &ItemStack,
    mouse: [f32; 2],
) {
    let screen = draw.size();
    let name = host.hover_name(stack);
    // The list key (without the grid's), as over a slot: the contents as a list.
    if !held(host, KEY_CONTENTS)
        && held(host, KEY_LIST)
        && let Some(View::Contents(contents)) = view_of(host, stack, true)
    {
        draw_summary(host, draw, mouse, screen, &name, &contents);
        return;
    }
    if held(host, KEY_CONTENTS)
        && let Some(View::Contents(contents)) = view_of(host, stack, true)
    {
        let [pw, ph] = panel_size(draw, &name, &contents);
        let at = place(mouse, screen, pw, ph);
        draw_contents_at(draw, at, &name, &contents, None);
        return;
    }
    if let Some(id) = map_id_of(stack).filter(|_| tooltip_maps_on(host)) {
        let ready = with_cache(|cache| {
            cache.hovered = Some(id);
            cache.ready(id)
        });
        if ready {
            let (side, rim) = tooltip_map_dims(host);
            let outer = side + rim * 2.0;
            let mut lines = vec![format!("Map #{id}")];
            if let Some((scale, locked)) = map_info(id) {
                lines.push(format!("Scale 1:{}", 1u32 << scale));
                lines.push(if locked { "Locked" } else { "Unlocked" }.to_string());
            }
            let w = lines
                .iter()
                .map(|line| draw.text_width(line))
                .fold(outer.max(draw.text_width(&name)), f32::max);
            let h = 12.0 + outer + 4.0 + lines.len() as f32 * 10.0;
            let [x, y] = place(mouse, screen, w + 8.0, h + 8.0);
            let (x, y) = (x + 4.0, y + 4.0);
            tooltip_box(draw, [x, y, w, h]);
            draw.text(&name, [x, y], TEXT_WHITE, true);
            draw_framed_map(host, draw, [x, y + 12.0], id);
            for (i, line) in lines.iter().enumerate() {
                let ly = y + 12.0 + outer + 4.0 + i as f32 * 10.0;
                draw.text(line, [x, ly], 0xFFAA_AAAA, true);
            }
            return;
        }
    }
    let _ = draw.gui_tooltip(&item_lines(host, stack), mouse);
}

// ---------------------------------------------------------------------------------------------
// The ender chest, as last seen
// ---------------------------------------------------------------------------------------------
//
// The server sends an ender chest's contents only while it is open, so the client remembers them
// from then: hovering an ender chest item shows what it held the last time it was opened, on the
// same server or world, until the game closes. Nothing is written to disk.

/// `minecraft:ender_chest`, resolved at registration.
static ENDER_CHEST: OnceLock<ItemKey> = OnceLock::new();
/// This mod's own tint for the ender chest panel, `0xRRGGBB`.
const ENDER_COLOR: u32 = 0x1F_4A4A;
/// The tick an ender chest screen last drew.
static ENDER_SEEN: AtomicU64 = AtomicU64::new(0);
/// The last seen contents, by server address or world folder.
static ENDER: Mutex<Option<HashMap<String, Vec<(usize, ItemStack)>>>> = Mutex::new(None);
/// The menu read's generation last remembered, plus one (0: none yet).
static ENDER_GEN: AtomicU64 = AtomicU64::new(0);

fn is_ender_chest(stack: &ItemStack) -> bool {
    Some(&stack.item()) == ENDER_CHEST.get()
}

/// Whose ender chest this is: the server's address, or the singleplayer world's folder.
fn ender_owner(host: &dyn ClientHost) -> Option<String> {
    let server = host.client_session().client_server()?;
    if let Some(folder) = server.save_folder {
        return Some(format!("world:{folder}"));
    }
    server.address.map(|address| format!("server:{address}"))
}

fn ender_memory(host: &dyn ClientHost) -> Option<Vec<(usize, ItemStack)>> {
    if !ENDER_MEMORY_ON.load(Ordering::Relaxed) {
        return None;
    }
    let owner = ender_owner(host)?;
    ENDER
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()?
        .get(&owner)
        .cloned()
}

/// Whether the open screen is an ender chest's: a chest-like menu (one to six rows: servers
/// often give a bigger one) opened on an ender chest block the player looks at, or, looking at
/// no block or entity, titled "Ender Chest" (the game's own key, the name in the selected
/// language, or English, as a server's `/ec` sends it, colours and decorations aside).
fn is_ender_screen(host: &dyn ClientHost, screen: &ScreenView<'_>) -> bool {
    if !screen
        .menu
        .is_some_and(|menu| menu.starts_with("minecraft:generic_9x"))
    {
        return false;
    }
    // Looking at a block, the block decides: a chest or barrel renamed "Ender Chest" in an anvil
    // is not one. Looking at an entity (a chest boat or minecart, which can be renamed too), it
    // isn't one either. Only with neither, as after a server's `/ec`, the title decides.
    match host.crosshair_target() {
        Some(mod_api::CrosshairTarget::Block { .. }) => return aimed_block_is(host, "ender_chest"),
        Some(mod_api::CrosshairTarget::Entity { .. }) => return false,
        _ => {}
    }
    let Some(title) = screen.title else {
        return false;
    };
    if matches!(&title.content, TextContent::Translatable { key, .. } if key == "container.enderchest")
    {
        return true;
    }
    let text = unsmall(&plain(host, title).to_lowercase());
    let local = host
        .translate("container.enderchest")
        .map(|name| name.to_lowercase());
    text.contains("ender chest")
        || text.contains("enderchest")
        || local.is_some_and(|name| !name.is_empty() && text.contains(&name))
}

/// Small-capital letters, as server menu titles often spell words ("ᴇɴᴅᴇʀ ᴄʜᴇꜱᴛ"), as plain ones.
fn unsmall(text: &str) -> String {
    const SMALL: [(char, char); 26] = [
        ('ᴀ', 'a'), ('ʙ', 'b'), ('ᴄ', 'c'), ('ᴅ', 'd'), ('ᴇ', 'e'), ('ꜰ', 'f'), ('ɢ', 'g'),
        ('ʜ', 'h'), ('ɪ', 'i'), ('ᴊ', 'j'), ('ᴋ', 'k'), ('ʟ', 'l'), ('ᴍ', 'm'), ('ɴ', 'n'),
        ('ᴏ', 'o'), ('ᴘ', 'p'), ('ǫ', 'q'), ('ʀ', 'r'), ('ꜱ', 's'), ('ᴛ', 't'), ('ᴜ', 'u'),
        ('ᴠ', 'v'), ('ᴡ', 'w'), ('x', 'x'), ('ʏ', 'y'), ('ᴢ', 'z'),
    ];
    text.chars()
        .map(|c| SMALL.iter().find(|(small, _)| *small == c).map_or(c, |(_, plain)| *plain))
        .collect()
}

/// Whether the crosshair is on a block `minecraft:<path>`.
fn aimed_block_is(host: &dyn ClientHost, path: &str) -> bool {
    match host.crosshair_target() {
        Some(mod_api::CrosshairTarget::Block { state, .. }) => host
            .block_state_string(state)
            .and_then(|id| {
                id.split('[')
                    .next()
                    .and_then(|id| id.rsplit(':').next())
                    .map(|p| p == path)
            })
            .unwrap_or(false),
        _ => false,
    }
}

/// While an ender chest is open, reads its slots every few ticks.
fn remember_ender(host: &dyn ClientHost, tick: u64) {
    if !ENDER_MEMORY_ON.load(Ordering::Relaxed)
        || tick.saturating_sub(ENDER_SEEN.load(Ordering::Relaxed)) > 2
    {
        return;
    }
    // From the menu read: copied again only once a pass is done and something changed.
    let (generation, stacks) = {
        let guard = SCAN.lock().unwrap_or_else(|p| p.into_inner());
        let Some(state) = guard.as_ref() else {
            return;
        };
        if state.pending > 0 || ENDER_GEN.load(Ordering::Relaxed) == state.generation + 1 {
            return;
        }
        // The chest's own slots come first, the player's 36 after them.
        let own = state.menu_slots.saturating_sub(36);
        if own == 0 || own % COLUMNS != 0 || own > 54 {
            return;
        }
        let stacks: Vec<(usize, ItemStack)> = state
            .stacks
            .range(0..own)
            .map(|(slot, stack)| (*slot, stack.clone()))
            .collect();
        (state.generation, stacks)
    };
    let Some(owner) = ender_owner(host) else {
        return;
    };
    ENDER_GEN.store(generation + 1, Ordering::Relaxed);
    ENDER
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get_or_insert_with(HashMap::new)
        .insert(owner, stacks);
}

// ---------------------------------------------------------------------------------------------
// A placed shulker box's own screen, tinted like the box
// ---------------------------------------------------------------------------------------------

/// The colour of the shulker box the player last right-clicked, `0xRRGGBB`; None after a click
/// on anything else.
static OPENED: Mutex<Option<u32>> = Mutex::new(None);

/// The vanilla shulker box screen: 176 x 166, 3 x 9 box slots, then the inventory and hotbar.
const SCREEN_W: f32 = 176.0;
const SCREEN_H: f32 = 166.0;
/// Top-left of each 9-wide slot row block (the slot frame, one pixel outside the item), rows.
const SCREEN_GRIDS: [(f32, f32, usize); 3] = [(7.0, 17.0, 3), (7.0, 83.0, 3), (7.0, 141.0, 1)];

/// The colour of a shulker box block or item named `id` (`minecraft:red_shulker_box`), or None
/// for anything else.
fn shulker_color_by_name(id: &str) -> Option<u32> {
    let path = id.split('[').next()?.rsplit(':').next()?;
    if path == "shulker_box" {
        return Some(PLAIN_SHULKER);
    }
    let dye = path.strip_suffix("_shulker_box")?;
    DYES.iter()
        .find(|(name, _)| *name == dye)
        .map(|(_, rgb)| *rgb)
}

/// The colour of the shulker box under the crosshair, the block whose screen is open.
fn aimed_shulker(host: &dyn ClientHost) -> Option<u32> {
    match host.crosshair_target()? {
        mod_api::CrosshairTarget::Block { state, .. } => {
            shulker_color_by_name(&host.block_state_string(state)?)
        }
        _ => None,
    }
}

/// The open placed shulker box's panel (its top left) and tint: the screen of a shulker box menu,
/// or of a 3-row chest-sized menu while the crosshair is on a shulker box.
fn shulker_screen(host: &dyn ClientHost, screen: &ScreenView<'_>) -> Option<([f32; 2], u32)> {
    let color =
        aimed_shulker(host).or_else(|| *OPENED.lock().unwrap_or_else(|p| p.into_inner()))?;
    let shulker_menu = screen.menu == Some("minecraft:shulker_box");
    if !shulker_menu && screen.slots != 63 {
        return None;
    }
    let [x, y, w, h] = screen.rect;
    let at = if (w - SCREEN_W).abs() <= 0.5 && (h - SCREEN_H).abs() <= 0.5 {
        [x, y]
    } else {
        // The rectangle is the whole window: the panel sits in its middle, as vanilla centres it.
        [
            x + ((w - SCREEN_W) / 2.0).floor(),
            y + ((h - SCREEN_H) / 2.0).floor(),
        ]
    };
    Some((at, soften(color)))
}

/// Whether labels on a face of this tint want white text.
fn dark_face(tint: u32) -> bool {
    let face = mul(0xC6, tint);
    let luma = ((face >> 16) & 0xFF) * 3 + ((face >> 8) & 0xFF) * 6 + (face & 0xFF);
    luma <= 1300
}

// ---------------------------------------------------------------------------------------------
// The mod
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
pub struct UniversalViewer;

#[mod_api::horizon_mod]
impl Hooks for UniversalViewer {
    fn register(&self, r: &mut dyn Registrar, _: &RegistrationContext) {
        let mut events = r.payload_handlers();
        // Optional: the mod still loads, and joins, a server that doesn't have it.
        let mut payloads = events.registrar("1").optional();

        let reply = payloads.play_to_client_typed::<MapData>(
            PayloadId("universal_viewer:map_data".into()),
            on_map_data,
        );
        *REPLY.lock().unwrap_or_else(|p| p.into_inner()) = Some(reply);

        let request = payloads.play_to_server_typed::<MapRequest>(
            PayloadId("universal_viewer:map_request".into()),
            on_map_request,
        );
        *REQUEST.lock().unwrap_or_else(|p| p.into_inner()) = Some(request);

        // Options > Mods > Universal Viewer: how Ctrl locks a contents panel.
        let _ = r.register_setting(
            mod_api::SettingSpec::choice(
                LOCK_MODE,
                "universal_viewer.setting.lock_mode",
                [
                    "universal_viewer.setting.lock_mode.hold",
                    "universal_viewer.setting.lock_mode.toggle",
                ],
                0,
            )
            .tooltip("universal_viewer.setting.lock_mode.tooltip"),
        );
        // How large a map's picture shows in its tooltip.
        let _ = r.register_setting(
            mod_api::SettingSpec::choice(
                TOOLTIP_MAP_SIZE,
                "universal_viewer.setting.tooltip_map_size",
                [
                    "universal_viewer.setting.tooltip_map_size.64",
                    "universal_viewer.setting.tooltip_map_size.96",
                    "universal_viewer.setting.tooltip_map_size.128",
                    "universal_viewer.setting.tooltip_map_size.off",
                ],
                2,
            )
            .tooltip("universal_viewer.setting.tooltip_map_size.tooltip"),
        );
        // Map pictures on slot icons (inventory, containers, hotbar).
        let _ = r.register_setting(
            mod_api::SettingSpec::choice(
                SLOT_MAPS,
                "universal_viewer.setting.slot_maps",
                [
                    "universal_viewer.setting.slot_maps.on",
                    "universal_viewer.setting.slot_maps.off",
                ],
                0,
            )
            .tooltip("universal_viewer.setting.slot_maps.tooltip"),
        );
        // The last opened ender chest, shown on an ender chest item and searched.
        let _ = r.register_setting(
            mod_api::SettingSpec::choice(
                ENDER_MEMORY,
                "universal_viewer.setting.ender_memory",
                [
                    "universal_viewer.setting.ender_memory.on",
                    "universal_viewer.setting.ender_memory.off",
                ],
                0,
            )
            .tooltip("universal_viewer.setting.ender_memory.tooltip"),
        );

        // The search field over container screens.
        let _ = r.register_setting(
            mod_api::SettingSpec::choice(
                SEARCH_BOX,
                "universal_viewer.setting.search_box",
                [
                    "universal_viewer.setting.search_box.on",
                    "universal_viewer.setting.search_box.off",
                ],
                0,
            )
            .tooltip("universal_viewer.setting.search_box.tooltip"),
        );

        // Options > Controls: the keys, rebindable.
        for (id, key) in KEYS {
            r.register_key_mapping(
                mod_api::KeyRegistration::new(id, key)
                    .label(&format!("universal_viewer.key.{id}"))
                    .context(mod_api::KeyConflictContext::Gui),
            );
        }

        // The fill bar and top item drawn on shulker boxes and bundles in a slot.
        let _ = r.register_setting(
            mod_api::SettingSpec::choice(
                SLOT_MARKS,
                "universal_viewer.setting.slot_marks",
                [
                    "universal_viewer.setting.slot_marks.both",
                    "universal_viewer.setting.slot_marks.bar",
                    "universal_viewer.setting.slot_marks.icon",
                    "universal_viewer.setting.slot_marks.off",
                ],
                0,
            )
            .tooltip("universal_viewer.setting.slot_marks.tooltip"),
        );
        let mut shulkers = HashSet::new();
        let mut bundles = HashSet::new();
        shulkers.insert(r.item_key("minecraft:shulker_box"));
        bundles.insert(r.item_key("minecraft:bundle"));
        for (dye, _) in DYES {
            shulkers.insert(r.item_key(&format!("minecraft:{dye}_shulker_box")));
            bundles.insert(r.item_key(&format!("minecraft:{dye}_bundle")));
        }
        let _ = SHULKERS.set(shulkers);
        let _ = ENDER_CHEST.set(r.item_key("minecraft:ender_chest"));
        let _ = BUNDLES.set(bundles);

        // The map picture inside a map's tooltip.
        let map = r.item_key("minecraft:filled_map");
        let _ = FILLED_MAP.set(map);
        r.item_part(map, MapIcon);
    }

    /// Leaving a server or world: answers still awaited from it are dropped, and every map
    /// picture is freed, so the next server's map with the same id never shows this one's.
    fn client_player_logging_out(
        &self,
        host: &mut dyn ClientHost,
        _: &mut mod_api::ClientPlayerLoggingOutEvent,
    ) {
        with_cache(|cache| {
            cache.end_connection();
            cache.forget_maps();
        });
        INFO.lock().unwrap_or_else(|p| p.into_inner()).take();
        flush_textures(host);
    }

    /// Server: a clock for the per-player reply budget.
    fn server_tick(&self, _: &mut dyn mod_api::ServerHost, _: &mut mod_api::ServerTickEvent<'_>) {
        SERVER_TICK.fetch_add(1, Ordering::Relaxed);
    }

    /// Once a tick: read the maps on screen from the game's own copy, ask the server for the
    /// others, and upload the pictures that changed.
    fn client_tick_pre(&self, host: &mut dyn ClientHost, _: &mut ClientTickPreEvent) {
        let tick = with_cache(|cache| {
            cache.tick += 1;
            cache.tick
        });
        // Controls may have rebound a key.
        if tick % 20 == 1 || BOUND.lock().unwrap_or_else(|p| p.into_inner()).is_none() {
            refresh_keys(&*host);
        }
        // The open menu's maps: a few slots each tick, all of them after a click.
        scan_step(&*host, tick);
        remember_ender(&*host, tick);
        ensure_palette(&*host);
        read_slot_maps(&*host, tick);
        read_ender_memory(&*host);
        read_slot_work(&*host);
        let view: &dyn ClientHost = &*host;
        let asks = with_cache(|cache| {
            cache.expire_answers(tick);
            let hovered = cache.hovered.take();
            let on_slots = std::mem::take(&mut cache.on_slots);
            let mut asks = Vec::new();
            let mut reads = 0;
            // The hovered map first, refreshed more often, then the slot icons.
            let wanted = hovered
                .iter()
                .map(|id| (*id, REFRESH_TICKS))
                .chain(on_slots.iter().map(|id| (*id, ICON_REFRESH_TICKS)));
            for (id, refresh) in wanted {
                if let Some(map) = cache.maps.get_mut(&id) {
                    map.seen = tick;
                }
                // The game's own copy first: no server help needed. Its revision tells when
                // the pixels changed, so they are copied only then.
                if let Some(revision) = view.map_revision(id) {
                    let known = cache.maps.contains_key(&id)
                        && cache.revision.get(&id) == Some(&revision);
                    if !known
                        && reads < MAP_READS_PER_TICK
                        && let Some(state) = view.map_data(id)
                    {
                        reads += 1;
                        record_map_info(id, state.scale, state.locked);
                        if cache.store(id, &state.colors) {
                            cache.revision.insert(id, revision);
                        }
                    }
                    // The game has it: read on a later tick if not yet, never asked of the server.
                    continue;
                }
                if tick % 2 == 1 || asks.len() >= ASKS_PER_TICK || asks.contains(&id) {
                    continue;
                }
                let have = cache.maps.contains_key(&id);
                let wait = if have { refresh } else { REFRESH_TICKS };
                let due = cache
                    .requested
                    .get(&id)
                    .is_none_or(|at| tick.saturating_sub(*at) > wait);
                if due && cache.ask(id, tick) {
                    cache.requested.insert(id, tick);
                    asks.push(id);
                }
            }
            asks
        });
        flush_textures(host);
        if asks.is_empty() {
            return;
        }
        let token = REQUEST.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if let Some(token) = token {
            for id in asks {
                // An unsupported peer (a server without the mod) just never answers.
                let _ = token.send(host, &MapRequest { id: VarInt(id) });
            }
        }
    }

    /// Remembers the colour of a shulker box the player right-clicks, for its screen.
    fn right_click_block(&self, host: HostSide, event: &mut RightClickBlockEvent<'_>) -> Flow {
        let HostSide::Client(host) = host else {
            return Flow::Continue;
        };
        let dimension = match event.click.dimension {
            LevelDimension::Overworld => "minecraft:overworld",
            LevelDimension::Nether => "minecraft:the_nether",
            LevelDimension::End => "minecraft:the_end",
            _ => {
                *OPENED.lock().unwrap_or_else(|p| p.into_inner()) = None;
                return Flow::Continue;
            }
        };
        let color = host
            .level(dimension)
            .and_then(|level| level.block(&*host as &dyn mod_api::Host, event.click.pos))
            .and_then(|block| host.block_item(block))
            .map(|item| color_of(&*host, item, "shulker_box", PLAIN_SHULKER, 0))
            .filter(|color| *color != 0);
        *OPENED.lock().unwrap_or_else(|p| p.into_inner()) = color;
        Flow::Continue
    }

    /// Repaints a placed shulker box's screen panel and slots in the box's colour, under its
    /// items and labels.
    fn screen_render_background(
        &self,
        host: &dyn ClientHost,
        event: &mut ScreenRenderBackgroundEvent<'_>,
    ) {
        let Some(([x, y], tint)) = shulker_screen(host, event.screen) else {
            return;
        };
        let draw = &mut *event.draw;
        let black = 0xFF00_0000;
        let (face, light, dark) = (mul(0xC6, tint), mul(0xFF, tint), mul(0x55, tint));
        let (w, h) = (SCREEN_W, SCREEN_H);
        draw.fill([x + 1.0, y, w - 2.0, 1.0], black);
        draw.fill([x + 1.0, y + h - 1.0, w - 2.0, 1.0], black);
        draw.fill([x, y + 1.0, 1.0, h - 2.0], black);
        draw.fill([x + w - 1.0, y + 1.0, 1.0, h - 2.0], black);
        draw.fill([x + 1.0, y + 1.0, w - 2.0, h - 2.0], face);
        draw.fill([x + 1.0, y + 1.0, w - 4.0, 2.0], light);
        draw.fill([x + 1.0, y + 1.0, 2.0, h - 4.0], light);
        draw.fill([x + 3.0, y + h - 3.0, w - 4.0, 2.0], dark);
        draw.fill([x + w - 3.0, y + 3.0, 2.0, h - 4.0], dark);
        // The slots where the screen really has them (its slot boxes are the 16 x 16 item
        // squares, the frame one pixel around), else vanilla's layout.
        let boxes = local_menu(host).and_then(|menu| menu.slot_boxes(host));
        match boxes {
            Some(boxes) if !boxes.is_empty() => {
                for [sx, sy, _, _] in boxes.into_iter().flatten() {
                    vanilla_slot(draw, sx - 1.0, sy - 1.0, tint);
                }
            }
            _ => {
                for (gx, gy, rows) in SCREEN_GRIDS {
                    for row in 0..rows {
                        for column in 0..COLUMNS {
                            let sx = x + gx + column as f32 * SLOT;
                            let sy = y + gy + row as f32 * SLOT;
                            vanilla_slot(draw, sx, sy, tint);
                        }
                    }
                }
            }
        }
    }

    /// On a dark box, writes the screen's labels again in white so they stay readable.
    fn screen_render_foreground(
        &self,
        host: &dyn ClientHost,
        event: &mut ScreenRenderForegroundEvent<'_>,
    ) {
        let tick = with_cache(|cache| cache.tick);
        SCREEN_SEEN.store(tick, Ordering::Relaxed);
        // Each check only while its setting is on.
        if ENDER_MEMORY_ON.load(Ordering::Relaxed) && is_ender_screen(host, event.screen) {
            ENDER_SEEN.store(tick, Ordering::Relaxed);
        }
        if SLOT_WORK.load(Ordering::Relaxed) {
            draw_menu_maps(host, &mut *event.draw, event.screen);
        }
        let Some(([x, y], tint)) = shulker_screen(host, event.screen) else {
            return;
        };
        if !dark_face(tint) {
            return;
        }
        let title = event
            .screen
            .title
            .map(|t| plain(host, t))
            .unwrap_or_default();
        let inventory = host
            .translate("container.inventory")
            .unwrap_or_else(|| "Inventory".to_string());
        event
            .draw
            .text(&title, [x + 8.0, y + 6.0], TEXT_WHITE, true);
        event
            .draw
            .text(&inventory, [x + 8.0, y + 72.0], TEXT_WHITE, true);
    }

    /// A hint on things that hold items, so the Shift trick is discoverable.
    fn render_tooltip_gather_components(
        &self,
        host: &dyn ClientHost,
        event: &mut RenderTooltipGatherComponentsEvent<'_>,
    ) -> Flow {
        if !held(host, KEY_CONTENTS)
            && !held(host, KEY_LIST)
            && matches!(view_of(host, event.stack, true), Some(View::Contents(_)))
        {
            event.elements.push(TooltipElement::Text(
                Text::literal(contents_hint()),
                // Bright red (`rgba`).
                0xFF55_55FF,
            ));
        }
        if let Some(View::Map(id)) = view_of(host, event.stack, false) {
            add_map_to_tooltip(host, event, id);
        }
        Flow::Continue
    }

    /// Takes the hover over for a map (always) or a container/bundle (with Shift held).
    fn render_tooltip_pre(
        &self,
        host: &dyn ClientHost,
        event: &mut RenderTooltipPreEvent<'_>,
    ) -> Flow {
        // Under a locked panel the panel answers the hover (`screen_render_post`).
        let cursor = [event.place.x as f32, event.place.y as f32];
        if locked_rect().is_some_and(|layout| layout.contains(cursor)) {
            return Flow::Cancel;
        }
        let Some(stack) = event.stack else {
            return Flow::Continue;
        };
        let shift = held(host, KEY_CONTENTS);
        // The list key (without the grid's) lists the contents instead of drawing their grid.
        let list = held(host, KEY_LIST) && !shift;
        let Some(view) = view_of(host, stack, shift || list) else {
            return Flow::Continue;
        };
        let title = event
            .elements
            .iter()
            .find_map(|element| match element {
                TooltipElement::Text(text, _) => Some(plain(host, text)),
                TooltipElement::Image(_) => None,
            })
            .unwrap_or_default();
        let title = if is_ender_chest(stack) {
            format!("{title} (last opened)")
        } else {
            title
        };
        let screen = [event.screen_width as f32, event.screen_height as f32];
        let draw = &mut *event.draw;

        match view {
            View::Contents(contents) if list => {
                draw_summary(host, draw, cursor, screen, &title, &contents);
            }
            View::Contents(contents) => {
                let [pw, ph] = panel_size(draw, &title, &contents);
                let at = place(cursor, screen, pw, ph);
                draw_contents_at(
                    draw,
                    at,
                    &title,
                    &contents,
                    Some(&lock_hint(false, lock_toggles(host))),
                );
                let tick = with_cache(|cache| cache.tick);
                *CANDIDATE.lock().unwrap_or_else(|p| p.into_inner()) = Some(Candidate {
                    tick,
                    title,
                    contents,
                    at,
                });
            }
            View::Map(id) => {
                // The picture is a component of the game's own tooltip (`add_map_to_tooltip`).
                with_cache(|cache| cache.hovered = Some(id));
                return Flow::Continue;
            }
        }
        Flow::Cancel
    }

    /// Maps on the hotbar, drawn over its items.
    fn gui_layer_post(&self, host: &dyn ClientHost, event: &mut GuiLayerPostEvent<'_>) {
        if event.layer != "minecraft:hotbar" || !SLOT_WORK.load(Ordering::Relaxed) {
            return;
        }
        let Some(scan) = current_scan() else {
            return;
        };
        // The player's inventory menu holds the hotbar at 36..45; any other menu ends with it.
        let first = match scan.menu_slots {
            46 => 36,
            n if n >= 9 => n - 9,
            _ => return,
        };
        let draw = &mut *event.draw;
        let [w, h] = draw.size();
        let left = (w / 2.0).floor() - 88.0;
        let marks = slot_marks(host);
        for (slot, mark) in scan.marks {
            if (first..first + 9).contains(&slot) {
                let at = [left + (slot - first) as f32 * 20.0, h - 19.0];
                draw_mark(draw, at, mark, marks);
            }
        }
    }

    /// Ctrl over a contents panel locks it in place (or unlocks it).
    fn screen_key_pressed_pre(
        &self,
        host: &dyn ClientHost,
        event: &mut ScreenKeyPressedPreEvent<'_>,
    ) -> Flow {
        // A focused search field takes every key but Escape, which only lets go of it, so typing
        // E or a hotbar number never closes the screen or moves an item.
        {
            let mut search = SEARCH.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(ui) = search_ui(host, &mut search, event.screen)
                && ui.widgets.focused().is_some()
            {
                if event.key == "key.keyboard.escape" {
                    ui.widgets.set_focus(host, None);
                } else {
                    ui.widgets.key_pressed(host, event.key, event.modifiers);
                    take_edit(ui);
                }
                return Flow::Cancel;
            }
        }
        let tick = with_cache(|cache| cache.tick);
        if !is_key(host, KEY_LOCK, event.key) {
            // A key can move items (a hotbar number, Q): look at the slots again soon.
            rescan_soon(tick);
            return Flow::Continue;
        }
        if event.repeat {
            return Flow::Continue;
        }
        let mut lock = LOCK.lock().unwrap_or_else(|p| p.into_inner());
        if lock.is_some() {
            if lock_toggles(host) {
                *lock = None;
            }
            return Flow::Continue;
        }
        let candidate = CANDIDATE.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(candidate) = candidate
            && tick.saturating_sub(candidate.tick) <= 2
        {
            *lock = Some(Locked {
                title: candidate.title,
                contents: candidate.contents,
                at: candidate.at,
                screen: event.screen.id.to_string(),
                menu: event.screen.menu.map(str::to_string),
                layout: None,
            });
        }
        Flow::Continue
    }

    /// A click on the locked panel stays on it, so it never takes the slot underneath.
    fn screen_mouse_button_pressed_pre(
        &self,
        host: &dyn ClientHost,
        event: &mut ScreenMouseButtonPressedPreEvent<'_>,
    ) -> Flow {
        {
            let mut search = SEARCH.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(ui) = search_ui(host, &mut search, event.screen) {
                let outcome = ui.widgets.mouse_pressed(
                    host,
                    event.screen.mouse,
                    event.button,
                    event.modifiers,
                );
                take_edit(ui);
                if outcome.handled() {
                    PRESS_EATEN.store(true, Ordering::Relaxed);
                    return Flow::Cancel;
                }
            }
        }
        if locked_rect().is_some_and(|layout| layout.contains(event.screen.mouse)) {
            PRESS_EATEN.store(true, Ordering::Relaxed);
            return Flow::Cancel;
        }
        Flow::Continue
    }

    fn screen_mouse_button_released_pre(
        &self,
        _: &dyn ClientHost,
        _: &mut ScreenMouseButtonReleasedPreEvent<'_>,
    ) -> Flow {
        if PRESS_EATEN.swap(false, Ordering::Relaxed) {
            return Flow::Cancel;
        }
        // A click may have moved a map: look at the slots again soon.
        rescan_soon(with_cache(|cache| cache.tick));
        Flow::Continue
    }

    /// The locked panel, over everything, and what the mouse points at in it.
    fn screen_render_post(&self, host: &dyn ClientHost, event: &mut ScreenRenderPostEvent<'_>) {
        {
            let mut search = SEARCH.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(ui) = search_ui(host, &mut search, event.screen) {
                let _ = ui.widgets.draw(&mut *event.draw, host, event.screen.mouse);
            }
        }
        let mut guard = LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let Some(locked) = guard.as_mut() else {
            return;
        };
        if event.screen.id != locked.screen || event.screen.menu != locked.menu.as_deref() {
            *guard = None;
            return;
        }
        // Hold mode: letting go of Ctrl lets go of the panel.
        if !lock_toggles(host) && !held(host, KEY_LOCK) {
            *guard = None;
            return;
        }
        let draw = &mut *event.draw;
        let layout = draw_contents_at(
            draw,
            locked.at,
            &locked.title,
            &locked.contents,
            Some(&lock_hint(true, lock_toggles(host))),
        );
        locked.layout = Some(layout);
        let mouse = event.screen.mouse;
        let contents = &locked.contents;
        let Some(cell) = layout.cell_at(mouse, contents.columns, contents.rows) else {
            return;
        };
        let Some((_, stack)) = contents.slots.iter().find(|(slot, _)| *slot == cell) else {
            return;
        };
        let sx = layout.grid[0] + (cell % contents.columns) as f32 * SLOT;
        let sy = layout.grid[1] + (cell / contents.columns) as f32 * SLOT;
        draw.fill([sx + 1.0, sy + 1.0, 16.0, 16.0], 0x80FF_FFFF);
        let stack = stack.clone();
        drop(guard);
        show_inner(host, draw, &stack, mouse);
    }

    /// Typing into a focused search field.
    fn screen_char_typed_pre(
        &self,
        host: &dyn ClientHost,
        event: &mut mod_api::ScreenCharTypedPreEvent<'_>,
    ) -> Flow {
        let mut search = SEARCH.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(ui) = search_ui(host, &mut search, event.screen)
            && ui.widgets.focused().is_some()
        {
            ui.widgets.char_typed(host, event.c);
            take_edit(ui);
            return Flow::Cancel;
        }
        Flow::Continue
    }

    /// Leaving the screen unlocks its panel.
    fn screen_closing(&self, _: &dyn ClientHost, _: &mut ScreenClosingEvent<'_>) {
        *SEARCH.lock().unwrap_or_else(|p| p.into_inner()) = None;
        set_query("");
        unlock();
        *CANDIDATE.lock().unwrap_or_else(|p| p.into_inner()) = None;
        rescan_soon(with_cache(|cache| cache.tick));
    }
}

// ---------------------------------------------------------------------------------------------
// Search: a field over the open container that finds items, also inside shulker boxes and bundles
// ---------------------------------------------------------------------------------------------

/// Outline of a matching slot, and the veil over the rest (this mod's own colours).
const SEARCH_HIT: u32 = 0xFFFF_D34D;
const SEARCH_DIM: u32 = 0xA000_0000;
/// The search field setting: shown (0) or hidden (1).
const SEARCH_BOX: &str = "search_box";

/// The search field of the open screen.
struct SearchUi {
    widgets: mod_api::client::widgets::Widgets,
    field: mod_api::client::widgets::WidgetId,
    /// The panel rect it was placed for.
    rect: [f32; 4],
}

static SEARCH: Mutex<Option<SearchUi>> = Mutex::new(None);
/// What the field holds, lowercased and trimmed: what the scan matches against.
static QUERY: Mutex<String> = Mutex::new(String::new());

fn current_query() -> String {
    QUERY.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

/// Takes the field's text as the search, and reads the menu again at once when it changed.
fn set_query(text: &str) {
    let query = text.trim().to_lowercase();
    let mut current = QUERY.lock().unwrap_or_else(|p| p.into_inner());
    if *current != query {
        *current = query;
        RESCAN_AT.store(with_cache(|cache| cache.tick) + 1, Ordering::Relaxed);
    }
}

/// How deep the search looks into holders inside holders: a bundle in a shulker box in the
/// remembered ender chest is three deep. Bundles can hold bundles, so this also bounds that.
const SEARCH_DEPTH: u32 = 3;

/// Whether `stack`'s name, or the name of something inside it (shulker boxes and bundles, and
/// the remembered ender chest, up to [`SEARCH_DEPTH`] holders deep), holds `query`.
/// Components that change an item's shown name; the rest (a box's or bundle's contents, a
/// map's id) never do, so the name is asked of the game once per item and these.
const NAME_COMPONENTS: [&str; 6] = [
    "minecraft:custom_name",
    "minecraft:item_name",
    "minecraft:potion_contents",
    "minecraft:profile",
    "minecraft:written_book_content",
    "minecraft:ominous_bottle_amplifier",
];

/// Names asked of the game, lower case, by item and name components; item ids read from NBT.
#[derive(Default)]
struct NameMemo {
    names: HashMap<(ItemKey, u64), String>,
    keys: HashMap<String, Option<ItemKey>>,
}

static NAMES: Mutex<Option<NameMemo>> = Mutex::new(None);
/// Names looked at, the search's measure of work in a tick.
static NAMES_LOOKED: AtomicU64 = AtomicU64::new(0);
/// Once a tick's search looked at this many names, the rest waits for the next tick.
const NAMES_PER_TICK: u64 = 3000;
/// Past this many names, the memo starts over (a few hundred KiB at most).
const NAMES_KEPT: usize = 8192;

/// The shown name of `item` with component patch `root`, lower case: asked of the game for a
/// bare stack carrying only the name components, once per different name.
fn name_lower(host: &dyn ClientHost, item: ItemKey, root: Option<&Tag>) -> String {
    NAMES_LOOKED.fetch_add(1, Ordering::Relaxed);
    let mut patch = mod_api::Compound::new();
    if let Some(Tag::Compound(root)) = root {
        for (key, value) in root.iter() {
            if NAME_COMPONENTS.contains(&key.to_string_lossy().as_ref()) {
                patch.insert(key.clone(), value.clone());
            }
        }
    }
    let hash = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        format!("{patch:?}").hash(&mut h);
        h.finish()
    };
    {
        let guard = NAMES.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(name) = guard.as_ref().and_then(|m| m.names.get(&(item, hash))) {
            return name.clone();
        }
    }
    let name = ItemStack::new(item, 1)
        .map(|mut bare| {
            if !patch.is_empty() {
                let _ = bare.apply_components(&patch);
            }
            host.hover_name(&bare).to_lowercase()
        })
        .unwrap_or_default();
    let mut guard = NAMES.lock().unwrap_or_else(|p| p.into_inner());
    let memo = guard.get_or_insert_with(NameMemo::default);
    if memo.names.len() >= NAMES_KEPT {
        memo.names.clear();
    }
    memo.names.insert((item, hash), name.clone());
    name
}

/// The item an NBT stack (`{id, count, components}`) is, asked of the game once per id.
fn key_of_id(host: &dyn ClientHost, id: &str) -> Option<ItemKey> {
    {
        let guard = NAMES.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(key) = guard.as_ref().and_then(|m| m.keys.get(id)) {
            return *key;
        }
    }
    let key = Identifier::parse(id).ok().and_then(|id| host.item_key(&id));
    NAMES
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get_or_insert_with(NameMemo::default)
        .keys
        .insert(id.to_string(), key);
    key
}

fn matches_search(host: &dyn ClientHost, stack: &ItemStack, query: &str) -> bool {
    let root = components(stack);
    if name_lower(host, stack.item(), root.as_ref()).contains(query) {
        return true;
    }
    if is_ender_chest(stack) {
        // The remembered chest's stacks, one level down.
        return ender_memory(host).is_some_and(|slots| {
            slots
                .iter()
                .any(|(_, inner)| matches_nbt_within(host, inner.item(), components(inner).as_ref(), query, 1))
        });
    }
    root.as_ref()
        .is_some_and(|root| inner_matches(host, root, query, 1))
}

/// Whether a stack inside a box or bundle (its item and component patch) or anything inside it,
/// down to `SEARCH_DEPTH`, matches: read straight from the NBT, no stack built.
fn matches_nbt_within(
    host: &dyn ClientHost,
    item: ItemKey,
    root: Option<&Tag>,
    query: &str,
    depth: u32,
) -> bool {
    if name_lower(host, item, root).contains(query) {
        return true;
    }
    depth < SEARCH_DEPTH && root.is_some_and(|root| inner_matches(host, root, query, depth + 1))
}

/// Whether anything in the container or bundle contents of component patch `root` matches.
fn inner_matches(host: &dyn ClientHost, root: &Tag, query: &str, depth: u32) -> bool {
    let nested = |item: &Tag| -> bool {
        let Some(Tag::String(id)) = item.get("id") else {
            return false;
        };
        let Some(key) = key_of_id(host, &id.to_string_lossy()) else {
            return false;
        };
        matches_nbt_within(host, key, item.get("components"), query, depth)
    };
    if let Some(Tag::List(entries)) = root.get("minecraft:container") {
        if entries
            .iter()
            .any(|entry| entry.get("item").is_some_and(nested))
        {
            return true;
        }
    }
    if let Some(Tag::List(entries)) = root.get("minecraft:bundle_contents") {
        return entries.iter().any(nested);
    }
    false
}

/// Whether the open screen gets a search field: a container screen whose slots the game places
/// (not creative, which has its own search), with the setting on.
fn searchable(host: &dyn ClientHost, screen: &ScreenView<'_>) -> bool {
    screen.id == "inventory"
        && host.setting_choice(SEARCH_BOX).unwrap_or(0) == 0
        && local_menu(host).is_some_and(|menu| menu.slot_boxes(host).is_some())
}

/// The field above the panel's top left, made (or moved) for `screen`; None where no field goes.
fn search_ui<'a>(
    host: &dyn ClientHost,
    guard: &'a mut Option<SearchUi>,
    screen: &ScreenView<'_>,
) -> Option<&'a mut SearchUi> {
    if !searchable(host, screen) {
        *guard = None;
        return None;
    }
    if guard.as_ref().is_some_and(|ui| ui.rect != screen.rect) {
        // The window moved (a resize, the recipe book): place it again, keeping the text.
        *guard = None;
    }
    if guard.is_none() {
        let [x, y, ..] = screen.rect;
        let mut field = mod_api::client::widgets::TextField::new([x + 1.0, y - 16.0, 110.0, 14.0], 40);
        field.suggestion = Some("Search items...".to_string());
        field.message = "Search".to_string();
        field.set_value(&current_query());
        let mut widgets = mod_api::client::widgets::Widgets::new();
        let id = widgets.add_text_field(field);
        *guard = Some(SearchUi {
            widgets,
            field: id,
            rect: screen.rect,
        });
    }
    let ui = guard.as_mut()?;
    // The placeholder shows only while the field is empty.
    let empty = ui.widgets.text_field(ui.field).is_some_and(|f| f.value().is_empty());
    if let Some(field) = ui.widgets.text_field_mut(ui.field) {
        field.suggestion = empty.then(|| "Search items...".to_string());
    }
    Some(ui)
}

/// The field's text after an edit, as the search.
fn take_edit(ui: &SearchUi) {
    if let Some(field) = ui.widgets.text_field(ui.field) {
        set_query(field.value());
    }
}

/// Draws the maps, shulker boxes and bundles of the open menu over their slots, with the hover
/// highlight back on top.
fn draw_menu_maps(host: &dyn ClientHost, draw: &mut dyn DrawContext, screen: &ScreenView<'_>) {
    let mouse = screen.mouse;
    let Some(scan) = current_scan() else {
        return;
    };
    if scan.marks.is_empty() && scan.hits.is_none() {
        return;
    }
    let marks = slot_marks(host);
    let boxes = local_menu(host)
        .and_then(|menu| menu.slot_boxes(host))
        .or_else(|| creative_slot_boxes(screen, scan.menu_slots));
    let Some(boxes) = boxes else {
        return;
    };
    if boxes.len() != scan.menu_slots {
        // Another menu than the one read; the next tick reads this one.
        return;
    }
    for (slot, mark) in scan.marks {
        let Some(Some([x, y, w, h])) = boxes.get(slot).copied() else {
            continue;
        };
        if draw_mark(draw, [x, y], mark, marks)
            && mouse[0] >= x
            && mouse[0] < x + w
            && mouse[1] >= y
            && mouse[1] < y + h
        {
            draw.fill([x, y, 16.0, 16.0], 0x80FF_FFFF);
        }
    }
    // The search: every other slot dimmed, the matches outlined.
    if let Some(hits) = scan.hits {
        for (slot, rect) in boxes.iter().enumerate() {
            let Some([x, y, _, _]) = *rect else {
                continue;
            };
            if hits.contains(&slot) {
                draw.fill([x - 1.0, y - 1.0, 18.0, 1.0], SEARCH_HIT);
                draw.fill([x - 1.0, y + 16.0, 18.0, 1.0], SEARCH_HIT);
                draw.fill([x - 1.0, y, 1.0, 16.0], SEARCH_HIT);
                draw.fill([x + 16.0, y, 1.0, 16.0], SEARCH_HIT);
            } else {
                draw.fill([x, y, 16.0, 16.0], SEARCH_DIM);
            }
        }
    }
}

/// The slot boxes of the creative screen, which the engine does not give: the player's inventory
/// menu (46 slots) placed as `CreativeModeInventoryScreen` places it. Every tab shows the hotbar
/// along the bottom; only the inventory tab (41 visible slots, against an item tab's 54) shows
/// the rest of the inventory and the offhand.
fn creative_slot_boxes(
    screen: &ScreenView<'_>,
    menu_slots: usize,
) -> Option<Vec<Option<[f32; 4]>>> {
    const INVENTORY_TAB_SLOTS: usize = 41;
    if screen.id != "creative" || menu_slots != 46 {
        return None;
    }
    let [ox, oy, ..] = screen.rect;
    let inventory_tab = screen.slots == INVENTORY_TAB_SLOTS;
    Some(
        (0..menu_slots)
            .map(|slot| {
                let at = match slot {
                    36..=44 => Some((9.0 + (slot - 36) as f32 * 18.0, 112.0)),
                    9..=35 if inventory_tab => Some((
                        9.0 + ((slot - 9) % 9) as f32 * 18.0,
                        54.0 + ((slot - 9) / 9) as f32 * 18.0,
                    )),
                    45 if inventory_tab => Some((35.0, 20.0)),
                    _ => None,
                };
                at.map(|(x, y)| [ox + x, oy + y, 16.0, 16.0])
            })
            .collect(),
    )
}

/// The map picture component of a map's tooltip.
#[derive(Default)]
pub struct MapIcon;

#[mod_api::horizon_part]
impl ItemPart for MapIcon {
    /// The map picture component `add_map_to_tooltip` put in the tooltip.
    fn tooltip_component_draw(
        &self,
        host: &dyn ClientHost,
        event: &mut TooltipComponentDrawEvent<'_>,
    ) {
        let Some(View::Map(id)) = view_of(host, event.stack, false) else {
            return;
        };
        if !with_cache(|cache| cache.ready(id)) {
            return;
        }
        draw_framed_map(host, &mut *event.draw, event.origin, id);
    }
}

// ---------------------------------------------------------------------------------------------
// Payload handlers
// ---------------------------------------------------------------------------------------------

/// Server: a client wants map `id`. Answer with its colours, in slices, when the world has it.
/// Never returns an error: a failed handler disconnects the player.
fn on_map_request(request: MapRequest, cx: &mut dyn IPayloadContext) -> Result<(), String> {
    let id = request.id.0;
    let Ok(player) = cx.player() else {
        return Ok(());
    };
    // Bounded work: a player gets at most `REPLIES_PER_SECOND` answers a second.
    if !allow_reply(player) {
        return Ok(());
    }
    let state = {
        let Ok(host) = cx.server_host() else {
            return Ok(());
        };
        // Only a map the player can see: one they carry or that the menu they have open
        // shows, directly or inside a shulker box or bundle there (what the Shift preview
        // shows them).
        if !player_sees_map(&*host, player, id) {
            return Ok(());
        }
        // Maps belong to the world, so any level reaches them.
        let Some(level) = host.level("minecraft:overworld") else {
            return Ok(());
        };
        level.map_data(host, id)
    };
    let Some(state) = state else {
        return Ok(());
    };
    let (scale, locked, colors) = (state.scale, state.locked, state.colors);
    if colors.len() != MAP_SIZE * MAP_SIZE {
        return Ok(());
    }
    let Some(token) = REPLY.lock().unwrap_or_else(|p| p.into_inner()).clone() else {
        return Ok(());
    };
    for (part, slice) in colors.chunks(PART_LEN).enumerate() {
        let data = MapData {
            id: VarInt(id),
            part: VarInt(part as i32),
            colors: slice.to_vec(),
            scale: VarInt(i32::from(scale)),
            locked,
        };
        if token.reply(cx, &data).is_err() {
            break;
        }
    }
    Ok(())
}

/// Server ticks so far: the reply budget's clock (a wasm mod has no wall clock).
static SERVER_TICK: AtomicU64 = AtomicU64::new(0);

/// Requests answered per player since the server tick each budget started.
static REPLY_BUDGET: Mutex<Option<HashMap<mod_api::PlayerRef, (u64, u32)>>> = Mutex::new(None);

/// Whether `player` may have one more map answered this second.
fn allow_reply(player: mod_api::PlayerRef) -> bool {
    let now = SERVER_TICK.load(Ordering::Relaxed);
    let mut guard = REPLY_BUDGET.lock().unwrap_or_else(|p| p.into_inner());
    let budget = guard.get_or_insert_with(HashMap::new);
    // Forget players idle for a while, so the table stays as small as the player list.
    budget.retain(|_, (since, _)| now.saturating_sub(*since) < BUDGET_TICKS * 10);
    let (since, used) = budget.entry(player).or_insert((now, 0));
    if now.saturating_sub(*since) >= BUDGET_TICKS {
        *since = now;
        *used = 0;
    }
    if *used >= REPLIES_PER_SECOND {
        return false;
    }
    *used += 1;
    true
}

/// Adds the map ids an item shows to `out`: its own, and those of the items it holds (a shulker
/// box's or a bundle's), two levels deep. `root` is the item's components.
fn collect_map_ids(root: &Tag, out: &mut HashSet<i32>, depth: u32) {
    if let Some(id) = root.get("minecraft:map_id").and_then(int) {
        out.insert(id);
    }
    if depth >= 2 {
        return;
    }
    for key in ["minecraft:container", "minecraft:bundle_contents"] {
        let Some(Tag::List(entries)) = root.get(key) else {
            continue;
        };
        for entry in entries {
            // A container entry is `{slot, item}`; a bundle's is the item itself.
            let item = entry.get("item").unwrap_or(entry);
            if let Some(components) = item.get("components") {
                collect_map_ids(components, out, depth + 1);
            }
        }
    }
}

/// Server: whether map `id` is in what `player` can see: their inventory, or the slots of the
/// menu they have open (a chest's, a shulker box's, their ender chest's), held items included.
fn player_sees_map(host: &dyn mod_api::ServerHost, player: mod_api::PlayerRef, id: i32) -> bool {
    let mut seen = HashSet::new();
    let mut look = |stack: &ItemStack| {
        if let Some(root) = components(stack) {
            collect_map_ids(&root, &mut seen, 0);
        }
    };
    let read = host as &dyn mod_api::Host;
    for (_, stack) in player.inventory_slots(read).unwrap_or_default() {
        look(&stack);
    }
    if let Some(menu) = player.container_menu(read)
        && let Some(count) = menu.slot_count(read)
    {
        for slot in 0..count {
            if let Some(Some(stack)) = menu.slot(read, slot) {
                look(&stack);
            }
        }
    }
    seen.contains(&id)
}

/// Client: one slice of a map's colours. Once all slices are in, keep the picture as RGBA.
fn on_map_data(data: MapData, _: &mut dyn IPayloadContext) -> Result<(), String> {
    let id = data.id.0;
    let part = data.part.0;
    if part < 0 || part as usize >= PARTS || data.colors.len() != PART_LEN {
        return Ok(());
    }
    let part = part as usize;
    let asked = with_cache(|cache| {
        if !cache.outstanding.contains_key(&id) {
            // Unasked or expired: ignored, so a server cannot make the client keep anything.
            return false;
        }
        if let Some(colors) = cache.take_slice(id, part, &data.colors) {
            // Without the palette yet the picture is dropped; it is asked for again later.
            cache.store(id, &colors);
        }
        true
    });
    if asked {
        record_map_info(id, data.scale.0.clamp(0, 4) as u8, data.locked);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slice(fill: u8) -> Vec<u8> {
        vec![fill; PART_LEN]
    }

    #[test]
    fn an_unasked_map_keeps_nothing() {
        let mut cache = Cache::default();
        assert_eq!(cache.take_slice(7, 0, &slice(1)), None);
        assert!(cache.partial.is_empty());
        assert!(cache.outstanding.is_empty());
    }

    #[test]
    fn an_asked_map_completes_and_is_no_longer_awaited() {
        let mut cache = Cache::default();
        assert!(cache.ask(7, 0));
        for part in 0..PARTS - 1 {
            assert_eq!(cache.take_slice(7, part, &slice(part as u8)), None);
        }
        let colors = cache.take_slice(7, PARTS - 1, &slice(9)).expect("complete");
        assert_eq!(colors.len(), MAP_SIZE * MAP_SIZE);
        assert_eq!(colors[0], 0);
        assert_eq!(colors[MAP_SIZE * MAP_SIZE - 1], 9);
        assert!(cache.partial.is_empty());
        assert!(cache.outstanding.is_empty());
        // A repeated answer after completion is unasked again.
        assert_eq!(cache.take_slice(7, 0, &slice(1)), None);
        assert!(cache.partial.is_empty());
    }

    #[test]
    fn bad_slices_keep_nothing() {
        let mut cache = Cache::default();
        assert!(cache.ask(7, 0));
        assert_eq!(cache.take_slice(7, PARTS, &slice(1)), None);
        assert_eq!(cache.take_slice(7, 0, &[1; 10]), None);
        assert!(cache.partial.is_empty());
    }

    #[test]
    fn requests_are_capped() {
        let mut cache = Cache::default();
        for id in 0..MAX_OUTSTANDING as i32 {
            assert!(cache.ask(id, 0));
        }
        assert!(!cache.ask(1000, 0));
        // Asking again for one already awaited only refreshes it.
        assert!(cache.ask(3, 5));
        assert_eq!(cache.outstanding.len(), MAX_OUTSTANDING);
    }

    #[test]
    fn incomplete_answers_expire() {
        let mut cache = Cache::default();
        assert!(cache.ask(7, 0));
        assert_eq!(cache.take_slice(7, 0, &slice(1)), None);
        assert_eq!(cache.partial.len(), 1);
        cache.expire_answers(ANSWER_TICKS);
        assert_eq!(cache.partial.len(), 1);
        cache.expire_answers(ANSWER_TICKS + 1);
        assert!(cache.partial.is_empty());
        assert!(cache.outstanding.is_empty());
        assert_eq!(cache.take_slice(7, 1, &slice(1)), None);
        assert!(cache.partial.is_empty());
    }

    #[test]
    fn ending_the_connection_forgets_everything() {
        let mut cache = Cache::default();
        assert!(cache.ask(7, 0));
        assert_eq!(cache.take_slice(7, 0, &slice(1)), None);
        cache.end_connection();
        assert!(cache.partial.is_empty());
        assert!(cache.outstanding.is_empty());
    }

    /// The palette the game would give: every packed id to an opaque grey of its own.
    fn test_palette() {
        let _ = PALETTE.set((0..=255u8).map(|p| [p, p, p, 255]).collect());
    }

    #[test]
    fn a_stored_map_waits_for_its_upload() {
        test_palette();
        let mut cache = Cache::default();
        assert!(cache.store(7, &vec![5; MAP_SIZE * MAP_SIZE]));
        assert!(!cache.ready(7));
        assert_eq!(cache.uploads.get(&7).map(Vec::len), Some(MAP_SIZE * MAP_SIZE * 4));
        // The same picture again uploads nothing more.
        cache.uploads.clear();
        assert!(cache.store(7, &vec![5; MAP_SIZE * MAP_SIZE]));
        assert!(cache.uploads.is_empty());
        assert!(!cache.store(8, &[1; 10]));
    }

    #[test]
    fn the_least_recently_drawn_map_is_freed() {
        test_palette();
        let mut cache = Cache::default();
        for id in 0..MAX_CACHED as i32 {
            cache.tick = id as u64 + 10;
            assert!(cache.store(id, &vec![1; MAP_SIZE * MAP_SIZE]));
            cache.maps.get_mut(&id).unwrap().live = true;
        }
        cache.maps.get_mut(&0).unwrap().seen = 1_000;
        assert!(cache.store(9_999, &vec![2; MAP_SIZE * MAP_SIZE]));
        assert_eq!(cache.maps.len(), MAX_CACHED);
        assert_eq!(cache.frees, vec![1]);
        assert!(cache.maps.contains_key(&0));
    }

    #[test]
    fn leaving_frees_every_picture() {
        test_palette();
        let mut cache = Cache::default();
        assert!(cache.store(1, &vec![1; MAP_SIZE * MAP_SIZE]));
        assert!(cache.store(2, &vec![1; MAP_SIZE * MAP_SIZE]));
        cache.maps.get_mut(&2).unwrap().live = true;
        cache.revision.insert(2, 4);
        cache.forget_maps();
        assert!(cache.maps.is_empty() && cache.uploads.is_empty() && cache.revision.is_empty());
        assert_eq!(cache.frees, vec![2]);
    }
}
