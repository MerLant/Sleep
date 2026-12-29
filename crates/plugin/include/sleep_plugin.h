/* Sleep plugins. Generated from crates/plugin/src, do not edit.
 *
 * A plugin is a folder with a library named plugin.dylib, plugin.so or
 * plugin.dll in it, next to whatever files it needs. The library exports one or
 * several of the functions at the end of this file: for sound, and for showing
 * the user's screen and watching those of others. It is loaded into the client's
 * process, with all of the client's rights, and never unloaded. What these
 * functions return must stay valid forever. Text is UTF-8.
 *
 * Sound: a node handles one track, the microphone or a received voice, in blocks
 * of 10 ms at 48 kHz, one node after another in the order the user chose. Every
 * track gets a node of its own from create(), and several may exist and run at
 * once, on different threads: keep signal state in the node, never in globals.
 * The functions of one node are never called at the same time. */

#ifndef SLEEP_PLUGIN_H
#define SLEEP_PLUGIN_H

#include <stdint.h>

#define SLEEP_SAMPLE_RATE 48000

// Samples in a block: 10 ms.
#define SLEEP_CHUNK 480

#define SLEEP_MAX_CHANNELS 2

// Hides what decoding and the network add to the time a picture takes.
#define Clock_DELAY 25000000

// The `abi_version` of everything a plugin exports.
#define SLEEP_ABI_VERSION 1

// The value of a parameter is 0 or 1.
#define SLEEP_SWITCH 0

#define SLEEP_RANGE 1

// Where a node usually belongs. The user may still move it.
#define SLEEP_ANYWHERE 0

#define SLEEP_BEFORE_GATE 1

// For nodes that bring sounds of their own. They are offered for the microphone
// only, not for received voices.
#define SLEEP_AFTER_GATE 2

#define SLEEP_OFF 0

#define SLEEP_MICROPHONE 1

// The received voices: each of them has its own node.
#define SLEEP_VOICES 2

// The user clicked one of the files kept for this node. Read it on another
// thread.
#define SLEEP_EVENT_FILE 0

// Fall silent; also sent when the user mutes.
#define SLEEP_EVENT_STOP 1

// 10 ms of a track, the microphone or a received voice. Channels are kept
// apart, not interleaved; beyond `channels` they mean nothing.
typedef struct sleep_block {
  // Changed in place, nominally -1 to 1.
  float samples[SLEEP_MAX_CHANNELS][SLEEP_CHUNK];
  // Sound for the user's own speakers: add to it, and set the monitor flag.
  float monitor[SLEEP_MAX_CHANNELS][SLEEP_CHUNK];
  // 1 or 2, never more than the plugin's `max_channels`. Not for nodes to
  // change.
  uint32_t channels;
  // Probability that somebody speaks in this track, 0 to 1.
  float speech;
  // Active, monitor, music. They matter for the microphone only; a received
  // voice is just played.
  uint32_t flags;
} sleep_block;
// The block will be sent. The gate clears it while nobody speaks. A node
// that sets it where it was clear must overwrite `samples`: they still
// hold what the gate stopped.
#define SLEEP_ACTIVE 1
// `monitor` holds something.
#define SLEEP_MONITOR 2
// Encode as music rather than speech.
#define SLEEP_MUSIC 4

typedef struct sleep_param {
  // Identifies the value in settings; never change it.
  const char *id;
  const char *name;
  const char *unit;
  // A switch or a range; `min`, `max` and `step` are those of a range.
  uint32_t control;
  float min;
  float max;
  float step;
  float initial;
} sleep_param;

typedef struct sleep_event {
  // File or stop.
  uint32_t kind;
  // Of the file; valid during the call only.
  const char *path;
} sleep_event;

typedef struct sleep_plugin {
  // Unique among all plugins; never change it. Only a-z, 0-9, _ and -.
  const char *id;
  const char *name;
  const char *about;
  // Anywhere, before or after the gate.
  uint32_t place;
  // 1 or 2. The node is left out of tracks with more channels.
  uint32_t max_channels;
  uint32_t param_count;
  const struct sleep_param *params;
  // Off, microphone or voices: runs there once the user allows the plugin.
  uint32_t on_by_default;
  // File name extensions separated by spaces, such as "wav mp3", or null. If
  // given, the user can add files; the client keeps copies of them and shows
  // a button for each.
  const char *file_types;
  // Not touched by the client.
  void *user_data;
  // Optional. Returns 0 if the file is of use, or anything else with a reason
  // in `error`. Runs on any thread and may be slow.
  int32_t (*check_file)(const struct sleep_plugin *plugin, const char *path, char *error, uint32_t error_size);
  // Creates a node, or returns null with a message in `error`. Runs on a
  // thread of its own and may be slow. `directory` is the plugin's folder.
  void *(*create)(const struct sleep_plugin *plugin, const char *directory, char *error, uint32_t error_size);
  // All parameter values in declared order. First called before `process`.
  void (*configure)(void *node, const float *values, uint32_t count);
  // Runs on the audio thread, too.
  void (*event)(void *node, const struct sleep_event *event);
  // Returns 0, or anything else with a message in `error`: the node is then
  // switched off. Runs on the audio thread and must take far less than 10 ms.
  int32_t (*process)(void *node, struct sleep_block *block, char *error, uint32_t error_size);
  void (*destroy)(void *node);
} sleep_plugin;

// What `sleep_plugin_library()` returns.
typedef struct sleep_library {
  uint32_t abi_version;
  uint32_t plugin_count;
  const struct sleep_plugin *plugins;
} sleep_library;

typedef struct sleep_share_request {
  // The stream should fit into these, keep the proportions of what it shows,
  // and have even sides.
  uint32_t max_width;
  uint32_t max_height;
  uint32_t fps;
  // Bits per second the network takes at first; see `set_bitrate`.
  uint32_t bitrate;
} sleep_share_request;

typedef struct sleep_packet {
  // On a 90 kHz clock.
  uint64_t time;
  // 0 or 1.
  uint32_t keyframe;
  uint32_t size;
  // Valid during the call.
  const uint8_t *data;
} sleep_packet;

// The functions may be called from any thread, until `stop` returns.
typedef struct sleep_share_events {
  // Pass it back.
  void *context;
  // The stream has this size, and would use this many bits per second at most.
  // Called before the first packet, and whenever the size changes.
  void (*format)(void *context, uint32_t width, uint32_t height, uint32_t bitrate);
  // Sends one access unit. Call it in the order of the stream.
  void (*packet)(void *context, const struct sleep_packet *packet);
  // It is over, say because the window was closed or cannot be encoded. The
  // client still calls `stop`.
  void (*ended)(void *context, const char *reason);
} sleep_share_events;

// `height` rows of `stride` bytes: 8-bit B, G, R, A.
typedef struct sleep_picture {
  uint32_t width;
  uint32_t height;
  uint32_t stride;
  // Valid during the call.
  const uint8_t *data;
} sleep_picture;

// The functions may be called from any thread, until `close` returns.
typedef struct sleep_watch_events {
  // Pass it back.
  void *context;
  // A picture for the client to draw, if the plugin has no view.
  void (*picture)(void *context, const struct sleep_picture *picture);
  // The view shows pictures of this size: for the first one, and whenever the
  // size changes.
  void (*drawn)(void *context, uint32_t width, uint32_t height);
} sleep_watch_events;

// Adds something that can be shown to a list. `id` is what `share` gets.
typedef void (*sleep_add_source)(void *context, const char *id, const char *title);

// What `sleep_plugin_video()` returns. A plugin can show the user's screen, or
// let the user watch those of others, or both: it has all functions of a part, or
// none.
//
// The other side of a call may use another plugin, so the stream is always H.264,
// Annex B, up to the constrained high profile: no B-frames, one reference
// picture, parameter sets in front of every keyframe, one access unit at a time,
// and the BT.601 matrix.
//
// The functions of one share or viewer are never called at the same time, but
// maybe on different threads.
typedef struct sleep_video {
  uint32_t abi_version;
  // Sharing. Calls `add` for everything that can be shown, screens first.
  // Returns 0, or anything else with a message in `error`. Runs on any thread,
  // may be slow and may ask the user for permission.
  int32_t (*list)(sleep_add_source add, void *context, char *error, uint32_t error_size);
  // Captures and encodes until it is stopped, or returns null with a message in
  // `error`. Starts with a keyframe. `request` and `events` are valid during
  // the call: copy them. Several may exist at once.
  //
  // While the picture stands still, send nothing, or a few packets that make it
  // sharper.
  void *(*share)(const char *id,
                 const struct sleep_share_request *request,
                 const struct sleep_share_events *events,
                 char *error,
                 uint32_t error_size);
  // The network takes this many bits per second now. Called often; use less if
  // the picture does not need as much.
  void (*set_bitrate)(void *share, uint32_t bitrate);
  // Somebody has begun to watch, or lost a packet. Send a keyframe soon, even if
  // the picture stands still.
  void (*request_keyframe)(void *share);
  // Must not return while an event is being sent, nor send any afterwards.
  void (*stop)(void *share);
  // Watching. Gets ready to show one stream, or returns null with a message in
  // `error`. Called on the main thread. `events` is valid during the call: copy
  // it.
  //
  // If `view` is not null, a plugin that can draw by itself, without a detour
  // through memory, puts there what the system's windows are made of: an NSView
  // on macOS, an HWND of the calling thread on Windows, there is nothing for
  // other systems yet. The client puts it into its window, and from then on decides about its place and size; the plugin
  // fits the picture into it, keeps its proportions, and leaves the rest black.
  //
  // Otherwise the plugin hands over pictures. Every one has to be able to do
  // that: if the window cannot take the view, the client closes the viewer, and
  // opens another with null for `view`.
  void *(*watch)(const struct sleep_watch_events *events, void **view, char *error, uint32_t error_size);
  // Shows one access unit; `data` is valid during the call. `time` is on a
  // 90 kHz clock, and may start anew. Returns 0, or anything else with a message
  // in `error`; the client then goes on with a keyframe.
  int32_t (*decode)(void *viewer, const uint8_t *data, uint32_t size, uint64_t time, char *error, uint32_t error_size);
  // The window may still hold on to the view for a moment.
  void (*close)(void *viewer);
} sleep_video;

#endif  /* SLEEP_PLUGIN_H */

#if defined(_WIN32)
#define SLEEP_EXPORT __declspec(dllexport)
#else
#define SLEEP_EXPORT __attribute__((visibility("default")))
#endif

#ifdef __cplusplus
extern "C" {
#endif

SLEEP_EXPORT const sleep_library *sleep_plugin_library(void);
SLEEP_EXPORT const sleep_video *sleep_plugin_video(void);

#ifdef __cplusplus
}
#endif
