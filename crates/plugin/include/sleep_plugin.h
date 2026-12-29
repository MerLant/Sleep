/* Sleep audio plugins, ABI version 1.
 *
 * A plugin is a folder with a library named plugin.dylib, plugin.so or
 * plugin.dll in it, next to whatever files it needs. The library exports
 * sleep_plugin_library(). It is loaded into the client's process, with all of
 * the client's rights, and never unloaded.
 *
 * A node handles one track, the microphone or a received voice, in blocks of
 * 10 ms at 48 kHz, one node after another in the order the user chose. Every
 * track gets a node of its own from create(), and several may exist and run at once, on different
 * threads: keep signal state in the node, never in globals. Text is UTF-8.
 */
#ifndef SLEEP_PLUGIN_H
#define SLEEP_PLUGIN_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define SLEEP_ABI_VERSION 1
#define SLEEP_CHUNK 480
#define SLEEP_MAX_CHANNELS 2

/* The flags matter for the microphone only; a received voice is just played.
 *
 * The block will be sent. The gate clears it while nobody speaks. A node that
 * sets it on a block where it was clear must overwrite `samples`: they still
 * hold what the gate stopped. */
#define SLEEP_ACTIVE 1u
/* `monitor` holds sound for the user's own speakers. */
#define SLEEP_MONITOR 2u
/* Encode as music rather than speech. */
#define SLEEP_MUSIC 4u

typedef struct sleep_block {
  /* Channels are kept apart; ignore those beyond `channels`. */
  float samples[SLEEP_MAX_CHANNELS][SLEEP_CHUNK]; /* in place, nominally -1..1 */
  float monitor[SLEEP_MAX_CHANNELS][SLEEP_CHUNK]; /* add to it, and set SLEEP_MONITOR */
  uint32_t channels; /* 1 or 2, at most max_channels; do not change it */
  float speech;      /* probability that somebody speaks in this track, 0..1 */
  uint32_t flags;
} sleep_block;

enum { SLEEP_SWITCH = 0, SLEEP_RANGE = 1 };

typedef struct sleep_param {
  const char *id; /* identifies the value in settings; never change it */
  const char *name;
  const char *unit;
  uint32_t control;          /* SLEEP_SWITCH (0 or 1) or SLEEP_RANGE */
  float min, max, step;      /* of a range */
  float initial;
} sleep_param;

/* Where the node usually belongs. The user may still move it. After the gate is
 * for nodes that bring sounds of their own: they are offered for the microphone
 * only, not for received voices. */
enum { SLEEP_ANYWHERE = 0, SLEEP_BEFORE_GATE = 1, SLEEP_AFTER_GATE = 2 };

/* The microphone, or the received voices: each of those has its own node. */
enum { SLEEP_OFF = 0, SLEEP_MICROPHONE = 1, SLEEP_VOICES = 2 };

enum { SLEEP_EVENT_FILE = 0, SLEEP_EVENT_STOP = 1 };

typedef struct sleep_event {
  uint32_t kind;
  /* SLEEP_EVENT_FILE: the user clicked one of the files kept for this node.
   * The path is valid during the call only. Read the file on another thread.
   * SLEEP_EVENT_STOP: fall silent; also sent when the user mutes. */
  const char *path;
} sleep_event;

typedef struct sleep_plugin {
  /* Unique among all plugins; never change it. Only a-z, 0-9, _ and -. */
  const char *id;
  const char *name;
  const char *about;
  uint32_t place;
  uint32_t max_channels; /* 1 or 2; left out of tracks with more channels */
  uint32_t param_count;
  const sleep_param *params;
  uint32_t on_by_default; /* SLEEP_OFF, ... : runs there once the user allows the plugin */
  /* File name extensions separated by spaces, such as "wav mp3", or NULL. If
   * given, the user can add files; the client keeps copies of them and shows
   * a button for each. */
  const char *file_types;
  void *user_data; /* not touched by the client */

  /* Optional. Returns 0 if the file is of use, or a reason in `error`. Runs on
   * any thread and may be slow. */
  int32_t (*check_file)(const struct sleep_plugin *self, const char *path, char *error, uint32_t error_size);
  /* Creates a node, or returns NULL with a message in `error`. Runs on a
   * thread of its own and may be slow. `directory` is the plugin's folder. */
  void *(*create)(const struct sleep_plugin *self, const char *directory, char *error, uint32_t error_size);
  /* All parameter values in declared order. First called before process. */
  void (*configure)(void *node, const float *values, uint32_t count);
  /* Runs on the audio thread, too. */
  void (*event)(void *node, const sleep_event *event);
  /* Returns 0, or anything else with a message in `error`: the node is then
   * switched off. Runs on the audio thread and must take far less than 10 ms. */
  int32_t (*process)(void *node, sleep_block *block, char *error, uint32_t error_size);
  void (*destroy)(void *node);
} sleep_plugin;

typedef struct sleep_library {
  uint32_t abi_version; /* SLEEP_ABI_VERSION */
  uint32_t plugin_count;
  const sleep_plugin *plugins;
} sleep_library;

/* Everything returned must stay valid forever. The functions of one node are
 * never called at the same time. */
#if defined(_WIN32)
__declspec(dllexport)
#else
__attribute__((visibility("default")))
#endif
const sleep_library *sleep_plugin_library(void);

#ifdef __cplusplus
}
#endif
#endif
