/* Sleep plugins. Generated from crates/plugin/src, do not edit.
 *
 * A plugin is a folder with a library named plugin.dylib, plugin.so or
 * plugin.dll in it, next to whatever files it needs. The library exports one or
 * several of the functions at the end of this file: for sound, for capturing the
 * screen, and for encoding and decoding video. It is loaded into the client's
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

// The data of the frame are `height` rows of `stride` bytes: 8-bit B, G, R, A.
#define SLEEP_FRAME_BGRA 0

// macOS: the data of the frame is a CVPixelBufferRef; `stride` is unused. Whoever
// retains it may read it even after the frame is released. Nothing is copied or
// converted if it is NV12 (420v) with the BT.601 matrix, and already fits the
// limits of the request.
#define SLEEP_FRAME_PIXEL_BUFFER 1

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

// A picture, and the duty to release it.
typedef struct sleep_frame {
  // BGRA or a pixel buffer.
  uint32_t kind;
  uint32_t width;
  uint32_t height;
  uint32_t stride;
  // Must not change until it is released.
  const void *data;
  void *owner;
  // Called with `owner` once, from any thread, by whoever is done with `data`.
  // The client may keep a frame for as long as the screen is still.
  void (*release)(void *owner);
} sleep_frame;

typedef struct sleep_screen_request {
  // The picture should fit into these, keep its proportions, and have even
  // sides.
  uint32_t max_width;
  uint32_t max_height;
  uint32_t fps;
  // The kinds of frames the client takes, best first. Use the first one you
  // can deliver, for the whole capture; if there is none, fail. Frames of any
  // other kind are dropped.
  uint32_t format_count;
  const uint32_t *formats;
} sleep_screen_request;

typedef struct sleep_screen_events {
  // Pass it back.
  void *context;
  // Hands a frame over, from any thread. Returns quickly. Do not repeat a
  // picture that has not changed.
  void (*frame)(void *context, const struct sleep_frame *frame);
  // Capture ended by itself, say because the window was closed.
  void (*ended)(void *context, const char *reason);
} sleep_screen_events;

// Adds something that can be shown to a list. `id` is what `start` gets.
typedef void (*sleep_screen_add)(void *context, const char *id, const char *title);

// What `sleep_plugin_screen()` returns. The plugin only delivers pictures; the
// client has them encoded, and sends them.
typedef struct sleep_screen {
  uint32_t abi_version;
  // Calls `add` for everything that can be shown, screens first. Returns 0, or
  // anything else with a message in `error`. Runs on any thread, may be slow
  // and may ask the user for permission.
  int32_t (*list)(sleep_screen_add add, void *context, char *error, uint32_t error_size);
  // Starts a capture, or returns null with a message in `error`. `request` and
  // `events` are valid during the call: copy them. Several captures may exist
  // at once.
  void *(*start)(const char *id,
                 const struct sleep_screen_request *request,
                 const struct sleep_screen_events *events,
                 char *error,
                 uint32_t error_size);
  // Must not return while an event is being sent, nor send any afterwards.
  void (*stop)(void *capture);
} sleep_screen;

typedef struct sleep_encoder_config {
  // Of the stream. Frames of another size are to be scaled.
  uint32_t width;
  uint32_t height;
  uint32_t fps;
  // Bits per second.
  uint32_t bitrate;
} sleep_encoder_config;

typedef struct sleep_packet {
  // As passed to `encode`.
  uint64_t time;
  // 0 or 1.
  uint32_t keyframe;
  uint32_t size;
  // Valid during the call.
  const uint8_t *data;
} sleep_packet;

// Takes a packet, from any thread, in the order of the frames.
typedef void (*sleep_on_packet)(void *context, const struct sleep_packet *packet);

// Both functions may be called from any thread, until `close_decoder` returns.
typedef struct sleep_decoder_events {
  // Pass it back.
  void *context;
  // Hands over a picture that was not drawn in a view, in BGRA.
  void (*picture)(void *context, const struct sleep_frame *picture);
  // The view shows pictures of this size: for the first one, and whenever the
  // size changes.
  void (*drawn)(void *context, uint32_t width, uint32_t height);
} sleep_decoder_events;

// What `sleep_plugin_codec()` returns: an encoder, a decoder or both.
//
// Of the plugins the user allows, the client takes the encoder and the decoder
// that were switched on last. The other side of a call may use another plugin,
// so the stream is always H.264, Annex B, up to the constrained high profile:
// no B-frames, one reference picture, parameter sets in front of every
// keyframe, one access unit at a time, and the BT.601 matrix.
//
// The functions of one encoder or decoder are never called at the same time,
// but maybe on different threads.
typedef struct sleep_codec {
  uint32_t abi_version;
  // The kinds of frames `encode` takes, best first. They are passed on to the
  // plugin that captures the screen. Unused without an encoder.
  uint32_t format_count;
  const uint32_t *formats;
  // Opens an encoder, or returns null with a message in `error`. `packet` may
  // be called until `close_encoder` returns. A plugin has all four functions
  // of the encoder, or this one is null.
  void *(*open_encoder)(const struct sleep_encoder_config *config,
                        sleep_on_packet packet,
                        void *context,
                        char *error,
                        uint32_t error_size);
  // Takes the frame over: it has to be released even if this fails. `time` is
  // on a 90 kHz clock. The first frame is always a keyframe, others if
  // `keyframe` is not 0. Returns 0, or anything else with a message in
  // `error`.
  int32_t (*encode)(void *encoder,
                    const struct sleep_frame *frame,
                    uint64_t time,
                    uint32_t keyframe,
                    char *error,
                    uint32_t error_size);
  void (*set_bitrate)(void *encoder, uint32_t bitrate);
  void (*close_encoder)(void *encoder);
  // Opens a decoder, or returns null with a message in `error`. With a `view`
  // from `open_view` it draws the pictures there, and reports their size.
  // Without one, `view` is null, it hands them over. Every decoder has to be
  // able to do that: not all systems can show a view. `events` is valid
  // during the call: copy it. A plugin has all three functions of the
  // decoder, or this one is null.
  void *(*open_decoder)(void *view, const struct sleep_decoder_events *events, char *error, uint32_t error_size);
  // Decodes one access unit; `data` is valid during the call. `time` is that
  // of the picture, on a 90 kHz clock, and may start anew. Returns 0, or
  // anything else with a message in `error`; the client then goes on with a
  // keyframe.
  int32_t (*decode)(void *decoder, const uint8_t *data, uint32_t size, uint64_t time, char *error, uint32_t error_size);
  void (*close_decoder)(void *decoder);
  // Opens a view, or returns null with a message in `error`. For a plugin that
  // shows pictures itself, without a detour through memory; null for others.
  // Called on the main thread.
  //
  // `platform_view` receives what the system's windows are made of: an NSView
  // on macOS, in no other view yet. The client puts it into its window, and
  // from then on decides about its place and size; the plugin fits the picture
  // into it, keeps its proportions, and leaves the rest black. If the window
  // cannot take it, the client closes the view and does without.
  void *(*open_view)(void **platform_view, char *error, uint32_t error_size);
  // Called once no decoder uses the view any more, from any thread. The window
  // may still hold on to the platform's view for a moment.
  void (*close_view)(void *view);
} sleep_codec;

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
SLEEP_EXPORT const sleep_screen *sleep_plugin_screen(void);
SLEEP_EXPORT const sleep_codec *sleep_plugin_codec(void);

#ifdef __cplusplus
}
#endif
