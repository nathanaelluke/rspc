//! Supported MPD and `rspc_*` command registry.
use crate::daemon::command_error::CommandError;

macro_rules! commands {
    ($($command:ident = $name:literal,)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Command {
            $($command,)*
        }
        impl Command {
            pub const NAMES: &[&str] = &[$($name,)*];

            pub fn parse(name: &str) -> Result<Self, CommandError> {
                match name {
                    $($name => Ok(Self::$command),)*
                    _ => Err(CommandError::unknown_command(name)),
                }
            }
        }
    };
}

commands! {
    // Only rspc has these.
    Identity = "rspc_identity",
    Shutdown = "rspc_shutdown",
    Diagnostics = "rspc_diagnostics",
    AuthReload = "rspc_auth_reload",
    ArtistAlbums = "rspc_artist_albums",
    SelectionInfo = "rspc_selection_info",
    LibraryAdd = "rspc_library_add",
    LibraryRemove = "rspc_library_remove",
    LibraryToggle = "rspc_library_toggle",
    LibraryItems = "rspc_library_items",
    PlaylistCreate = "rspc_playlist_create",
    LibraryUpdate = "rspc_library_update",
    Gx = "rspc_gx",
    GxStars = "rspc_gx_stars",
    GxSet = "rspc_gx_set",
    GxAdd = "rspc_gx_add",
    GxEndless = "rspc_gx_endless",
    GxPlay = "rspc_gx_play",
    GxReload = "rspc_gx_reload",

    // The connection.
    Ping = "ping",
    Password = "password",
    Close = "close",
    Idle = "idle",
    NoIdle = "noidle",
    Commands = "commands",
    NotCommands = "notcommands",
    BinaryLimit = "binarylimit",
    TagTypes = "tagtypes",
    StringNormalization = "stringnormalization",
    Config = "config",
    UrlHandlers = "urlhandlers",
    Channels = "channels",
    Decoders = "decoders",
    Outputs = "outputs",
    EnableOutput = "enableoutput",
    DisableOutput = "disableoutput",
    ToggleOutput = "toggleoutput",
    GetPartitions = "getpartitions",
    ListPartitions = "listpartitions",
    Partition = "partition",

    // Playback.
    Status = "status",
    CurrentSong = "currentsong",
    ClearError = "clearerror",
    Play = "play",
    PlayId = "playid",
    Pause = "pause",
    Stop = "stop",
    Next = "next",
    Previous = "previous",
    Seek = "seek",
    SeekId = "seekid",
    SeekCur = "seekcur",
    SetVol = "setvol",
    Volume = "volume",
    GetVol = "getvol",
    Repeat = "repeat",
    Random = "random",
    Single = "single",
    Consume = "consume",
    Crossfade = "crossfade",

    // The queue.
    Stats = "stats",
    PlaylistInfo = "playlistinfo",
    PlaylistId = "playlistid",
    PlChanges = "plchanges",
    PlChangesPosId = "plchangesposid",
    Add = "add",
    AddId = "addid",
    Clear = "clear",
    Delete = "delete",
    DeleteId = "deleteid",
    Move = "move",
    MoveId = "moveid",
    Swap = "swap",
    SwapId = "swapid",
    Shuffle = "shuffle",

    // The library.
    List = "list",
    Find = "find",
    Search = "search",
    FindAdd = "findadd",
    SearchAdd = "searchadd",
    LsInfo = "lsinfo",
    ListAll = "listall",
    ListAllInfo = "listallinfo",
    ListFiles = "listfiles",
    AlbumArt = "albumart",
    ReadPicture = "readpicture",
    Update = "update",
    Rescan = "rescan",

    // Playlists.
    ListPlaylists = "listplaylists",
    ListPlaylist = "listplaylist",
    ListPlaylistInfo = "listplaylistinfo",
    Load = "load",
    PlaylistAdd = "playlistadd",
    PlaylistDelete = "playlistdelete",
    PlaylistMove = "playlistmove",
    PlaylistClear = "playlistclear",
    Save = "save",
    Rename = "rename",
    Rm = "rm",
}
