// Freestanding Ghostty builds disable graphics. Use the native C API for these
// cases.
#include <ghostty/vt.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static void check(GhosttyResult result) {
  if (result != GHOSTTY_SUCCESS) {
    fprintf(stderr, "Ghostty graphics error: %d\n", result);
    exit(1);
  }
}

static void reply(GhosttyTerminal terminal, void *userdata, const uint8_t *data,
                  size_t len) {
  (void)terminal;
  (void)userdata;
  static int first = 1;
  for (size_t i = 0; i < len; i++) {
    printf("%s%u", first ? "" : ",", data[i]);
    first = 0;
  }
}

int main(int argc, char **argv) {
  if (argc != 3)
    return 1;
  GhosttyTerminal term;
  check(ghostty_terminal_new(NULL, &term, 12, 6));
  check(ghostty_terminal_resize(term, 12, 6, 6, 13));
  check(ghostty_terminal_set(term, GHOSTTY_TERMINAL_OPT_WRITE_PTY, reply));
  char *end;
  uint64_t limit = strtoull(argv[2], &end, 10);
  if (end == argv[2] || *end || limit > 1024 * 1024)
    return 1;
  check(ghostty_terminal_set(
      term, GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_STORAGE_LIMIT, &limit));
  uint8_t bytes[4096];
  size_t n = fread(bytes, 1, sizeof bytes, stdin);
  if (ferror(stdin) || !feof(stdin) || !n)
    return 1;
  printf("{\"events\":[],\"reply\":[");
  size_t chunk = strcmp(argv[1], "byte") == 0 ? 1 : n;
  for (size_t i = 0; i < n; i += chunk)
    ghostty_terminal_vt_write(term, bytes + i, chunk);
  uint16_t x, y;
  check(ghostty_terminal_get(term, GHOSTTY_TERMINAL_DATA_CURSOR_X, &x));
  check(ghostty_terminal_get(term, GHOSTTY_TERMINAL_DATA_CURSOR_Y, &y));
  GhosttyKittyGraphics graphics;
  check(ghostty_terminal_get(term, GHOSTTY_TERMINAL_DATA_KITTY_GRAPHICS,
                             &graphics));
  GhosttyKittyGraphicsPlacementIterator it;
  check(ghostty_kitty_graphics_placement_iterator_new(NULL, &it));
  check(ghostty_kitty_graphics_get(
      graphics, GHOSTTY_KITTY_GRAPHICS_DATA_PLACEMENT_ITERATOR, &it));
  GhosttyKittyGraphicsImage image = ghostty_kitty_graphics_image(graphics, 1);
  int count = 0;
  while (ghostty_kitty_graphics_placement_next(it)) {
    int32_t col, row;
    GhosttyResult position = ghostty_kitty_graphics_placement_viewport_pos(
        it, image, term, &col, &row);
    if (position == GHOSTTY_NO_VALUE)
      continue;
    check(position);
    count++;
  }
  ghostty_kitty_graphics_placement_iterator_free(it);
  printf("],\"cursor\":[%u,%u],\"graphics\":{\"placements\":%d,\"pixels\":", x,
         y, count);
  if (image) {
    GhosttyString pixels;
    check(ghostty_kitty_graphics_image_get(
        image, GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_PIXELS, &pixels));
    printf("[");
    for (size_t i = 0; i < pixels.len; i++)
      printf("%s%u", i ? "," : "", pixels.ptr[i]);
    printf("]");
  } else
    printf("null");
  puts("}}");
  ghostty_terminal_free(term);
}
