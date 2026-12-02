#include <dlfcn.h>
#include <fcntl.h>
#include <limits.h>
#include <mach/mach.h>
#include <mach-o/dyld.h>
#include <mach-o/getsect.h>
#include <mach-o/loader.h>
#include <mach-o/nlist.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include <CommonCrypto/CommonKeyDerivation.h>

typedef struct sqlite3 sqlite3;

#define SQLITE_OK 0

// ---- Minimal fishhook (symbol rebinding) ----
// Based on the public domain/BSD-licensed fishhook implementation.

struct rebinding {
  const char *name;
  void *replacement;
  void **replaced;
};

struct rebindings_entry {
  struct rebinding *rebindings;
  size_t rebindings_nel;
  struct rebindings_entry *next;
};

static struct rebindings_entry *rebindings_head;

static int prepend_rebindings(struct rebindings_entry **head, struct rebinding rebindings[],
                              size_t nel) {
  struct rebindings_entry *new_entry =
      (struct rebindings_entry *)malloc(sizeof(struct rebindings_entry));
  if (!new_entry) {
    return -1;
  }
  new_entry->rebindings = (struct rebinding *)malloc(sizeof(struct rebinding) * nel);
  if (!new_entry->rebindings) {
    free(new_entry);
    return -1;
  }
  memcpy(new_entry->rebindings, rebindings, sizeof(struct rebinding) * nel);
  new_entry->rebindings_nel = nel;
  new_entry->next = *head;
  *head = new_entry;
  return 0;
}

#if __LP64__
typedef struct mach_header_64 mach_header_t;
typedef struct segment_command_64 segment_command_t;
typedef struct section_64 section_t;
typedef struct nlist_64 nlist_t;
#define LC_SEGMENT_ARCH_DEPENDENT LC_SEGMENT_64
#else
typedef struct mach_header mach_header_t;
typedef struct segment_command segment_command_t;
typedef struct section section_t;
typedef struct nlist nlist_t;
#define LC_SEGMENT_ARCH_DEPENDENT LC_SEGMENT
#endif

static void perform_rebinding_with_section(struct rebindings_entry *rebindings, section_t *section,
                                           intptr_t slide, nlist_t *symtab, char *strtab,
                                           uint32_t *indirect_symtab) {
  if ((section->flags & SECTION_TYPE) != S_LAZY_SYMBOL_POINTERS &&
      (section->flags & SECTION_TYPE) != S_NON_LAZY_SYMBOL_POINTERS) {
    return;
  }

  uint32_t *indirect_symbol_indices = indirect_symtab + section->reserved1;
  void **indirect_symbol_bindings = (void **)((uintptr_t)slide + section->addr);
  size_t count = (size_t)(section->size / sizeof(void *));

  for (size_t i = 0; i < count; i++) {
    uint32_t sym_index = indirect_symbol_indices[i];
    if (sym_index == INDIRECT_SYMBOL_ABS || sym_index == INDIRECT_SYMBOL_LOCAL ||
        sym_index == (INDIRECT_SYMBOL_ABS | INDIRECT_SYMBOL_LOCAL)) {
      continue;
    }

    uint32_t strx = symtab[sym_index].n_un.n_strx;
    if (strx == 0) {
      continue;
    }
    char *symname = strtab + strx;
    if (symname[0] == '_') {
      symname++;
    }

    for (struct rebindings_entry *cur = rebindings; cur; cur = cur->next) {
      for (size_t j = 0; j < cur->rebindings_nel; j++) {
        if (strcmp(symname, cur->rebindings[j].name) != 0) {
          continue;
        }

        if (cur->rebindings[j].replaced && *(cur->rebindings[j].replaced) == NULL) {
          *(cur->rebindings[j].replaced) = indirect_symbol_bindings[i];
        }

        vm_address_t addr = (vm_address_t)((uintptr_t)indirect_symbol_bindings);
        vm_size_t size = (vm_size_t)section->size;
        kern_return_t kr = vm_protect(mach_task_self(), addr, size, false,
                                      VM_PROT_READ | VM_PROT_WRITE | VM_PROT_COPY);
        if (kr != KERN_SUCCESS) {
          continue;
        }

        indirect_symbol_bindings[i] = cur->rebindings[j].replacement;
        goto next_symbol;
      }
    }
  next_symbol:
    (void)0;
  }
}

static void rebind_symbols_for_image(const struct mach_header *header, intptr_t slide) {
  Dl_info info;
  if (dladdr(header, &info) == 0) {
    return;
  }

  segment_command_t *cur_seg_cmd;
  segment_command_t *linkedit_segment = NULL;
  struct symtab_command *symtab_cmd = NULL;
  struct dysymtab_command *dysymtab_cmd = NULL;

  uintptr_t cur = (uintptr_t)header + sizeof(mach_header_t);
  for (uint32_t i = 0; i < header->ncmds; i++) {
    struct load_command *load_cmd = (struct load_command *)cur;
    if (load_cmd->cmd == LC_SEGMENT_ARCH_DEPENDENT) {
      cur_seg_cmd = (segment_command_t *)cur;
      if (strcmp(cur_seg_cmd->segname, SEG_LINKEDIT) == 0) {
        linkedit_segment = cur_seg_cmd;
      }
    } else if (load_cmd->cmd == LC_SYMTAB) {
      symtab_cmd = (struct symtab_command *)cur;
    } else if (load_cmd->cmd == LC_DYSYMTAB) {
      dysymtab_cmd = (struct dysymtab_command *)cur;
    }
    cur += load_cmd->cmdsize;
  }

  if (!linkedit_segment || !symtab_cmd || !dysymtab_cmd) {
    return;
  }

  uintptr_t linkedit_base =
      (uintptr_t)slide + linkedit_segment->vmaddr - linkedit_segment->fileoff;
  nlist_t *symtab = (nlist_t *)(linkedit_base + symtab_cmd->symoff);
  char *strtab = (char *)(linkedit_base + symtab_cmd->stroff);
  uint32_t *indirect_symtab = (uint32_t *)(linkedit_base + dysymtab_cmd->indirectsymoff);

  cur = (uintptr_t)header + sizeof(mach_header_t);
  for (uint32_t i = 0; i < header->ncmds; i++) {
    struct load_command *load_cmd = (struct load_command *)cur;
    if (load_cmd->cmd == LC_SEGMENT_ARCH_DEPENDENT) {
      cur_seg_cmd = (segment_command_t *)cur;
      if (strcmp(cur_seg_cmd->segname, SEG_DATA) != 0 &&
          strcmp(cur_seg_cmd->segname, "__DATA_CONST") != 0) {
        cur += load_cmd->cmdsize;
        continue;
      }

      for (uint32_t j = 0; j < cur_seg_cmd->nsects; j++) {
        section_t *sect = (section_t *)(cur + sizeof(segment_command_t) + sizeof(section_t) * j);
        perform_rebinding_with_section(rebindings_head, sect, slide, symtab, strtab,
                                       indirect_symtab);
      }
    }
    cur += load_cmd->cmdsize;
  }
}

static int rebind_symbols(struct rebinding rebindings[], size_t nel) {
  int retval = prepend_rebindings(&rebindings_head, rebindings, nel);
  if (retval < 0) {
    return retval;
  }

  static bool registered = false;
  if (!registered) {
    registered = true;
    _dyld_register_func_for_add_image(rebind_symbols_for_image);
  }

  uint32_t image_count = _dyld_image_count();
  for (uint32_t i = 0; i < image_count; i++) {
    rebind_symbols_for_image(_dyld_get_image_header(i), _dyld_get_image_vmaddr_slide(i));
  }
  return 0;
}

// ---- Multi-DB Dumper Logic ----

static int (*orig_sqlite3_key)(sqlite3 *db, const void *pKey, int nKey) = NULL;
static int (*orig_sqlite3_key_v2)(sqlite3 *db, const char *zDbName, const void *pKey, int nKey) =
    NULL;
static const char *(*sqlite3_db_filename_fn)(sqlite3 *db, const char *zDbName) = NULL;
static int (*orig_CCKeyDerivationPBKDF)(CCPBKDFAlgorithm algorithm, const char *password,
                                        size_t passwordLen, const uint8_t *salt, size_t saltLen,
                                        CCPseudoRandomAlgorithm prf, uint32_t rounds,
                                        uint8_t *derivedKey, size_t derivedKeyLen) = NULL;

struct db_salt_entry {
  uint8_t salt[16];
  uint8_t mac_salt[16];
  char rel_path[256];
  bool captured_raw;
  bool captured_passphrase;
};

static pthread_mutex_t g_mutex = PTHREAD_MUTEX_INITIALIZER;
static struct db_salt_entry *g_entries = NULL;
static size_t g_entries_len = 0;
static bool g_manifest_loaded = false;

static void log_line(const char *fmt, ...) {
  const char *log_path = getenv("WXKIT_KEY_LOG");
  if (!log_path || !log_path[0]) {
    return;
  }
  int fd = open(log_path, O_WRONLY | O_CREAT | O_APPEND, 0600);
  if (fd < 0) {
    return;
  }
  va_list ap;
  va_start(ap, fmt);
  vdprintf(fd, fmt, ap);
  va_end(ap);
  dprintf(fd, "\n");
  close(fd);
}

static int hex_nibble(char c) {
  if (c >= '0' && c <= '9') {
    return c - '0';
  }
  if (c >= 'a' && c <= 'f') {
    return 10 + (c - 'a');
  }
  if (c >= 'A' && c <= 'F') {
    return 10 + (c - 'A');
  }
  return -1;
}

static bool hex_decode_16(const char *hex, uint8_t out[16]) {
  for (size_t i = 0; i < 16; i++) {
    int hi = hex_nibble(hex[i * 2]);
    int lo = hex_nibble(hex[i * 2 + 1]);
    if (hi < 0 || lo < 0) {
      return false;
    }
    out[i] = (uint8_t)((hi << 4) | lo);
  }
  return true;
}

static void hex_encode(const uint8_t *in, size_t len, char *out, size_t out_size) {
  static const char *hex = "0123456789abcdef";
  if (out_size < (len * 2 + 1)) {
    return;
  }
  for (size_t i = 0; i < len; i++) {
    out[i * 2] = hex[(in[i] >> 4) & 0xF];
    out[i * 2 + 1] = hex[in[i] & 0xF];
  }
  out[len * 2] = '\0';
}

static bool normalize_hex_64(const char *src, char out[65]) {
  for (size_t i = 0; i < 64; i++) {
    char c = src[i];
    if (hex_nibble(c) < 0) {
      return false;
    }
    out[i] = (c >= 'A' && c <= 'F') ? (char)(c - 'A' + 'a') : c;
  }
  out[64] = '\0';
  return true;
}

static bool ends_with_rel_path(const char *filename, const char *rel_path) {
  if (!filename || !rel_path || !rel_path[0]) {
    return false;
  }
  size_t flen = strlen(filename);
  size_t rlen = strlen(rel_path);
  if (flen < rlen) {
    return false;
  }
  if (memcmp(filename + (flen - rlen), rel_path, rlen) != 0) {
    return false;
  }
  return flen == rlen || filename[flen - rlen - 1] == '/';
}

// Caller must hold g_mutex.
static void load_manifest_locked(void) {
  if (g_manifest_loaded) {
    return;
  }
  g_manifest_loaded = true;

  const char *manifest_path = getenv("WXKIT_SALT_MANIFEST");
  if (!manifest_path || !manifest_path[0]) {
    return;
  }
  FILE *fp = fopen(manifest_path, "r");
  if (!fp) {
    log_line("[warn] failed to open manifest: %s", manifest_path);
    return;
  }

  char line[512];
  while (fgets(line, sizeof(line), fp) != NULL) {
    size_t len = strlen(line);
    while (len > 0 && (line[len - 1] == '\n' || line[len - 1] == '\r')) {
      line[--len] = '\0';
    }
    char *tab = strchr(line, '\t');
    if (!tab || (size_t)(tab - line) != 32) {
      continue;
    }
    const char *rel = tab + 1;
    if (!rel[0] || strlen(rel) >= sizeof(((struct db_salt_entry *)0)->rel_path)) {
      continue;
    }

    struct db_salt_entry entry;
    memset(&entry, 0, sizeof(entry));
    if (!hex_decode_16(line, entry.salt)) {
      continue;
    }
    for (size_t i = 0; i < 16; i++) {
      entry.mac_salt[i] = (uint8_t)(entry.salt[i] ^ 0x3a);
    }
    snprintf(entry.rel_path, sizeof(entry.rel_path), "%s", rel);

    struct db_salt_entry *grown = (struct db_salt_entry *)realloc(
        g_entries, sizeof(struct db_salt_entry) * (g_entries_len + 1));
    if (!grown) {
      break;
    }
    g_entries = grown;
    g_entries[g_entries_len++] = entry;
  }

  fclose(fp);
  log_line("[init] loaded manifest entries: %zu", g_entries_len);
}

static bool append_key_line(const char *rel_path, const char *mode, const char *key_hex) {
  const char *out_path = getenv("WXKIT_KEYS_OUT");
  if (!out_path || !out_path[0] || !rel_path || !mode || !key_hex) {
    return false;
  }
  char record[512];
  int n = snprintf(record, sizeof(record), "%s\t%s\t%s\n", rel_path, mode, key_hex);
  if (n <= 0 || (size_t)n >= sizeof(record)) {
    return false;
  }
  int fd = open(out_path, O_WRONLY | O_CREAT | O_APPEND, 0600);
  if (fd < 0) {
    return false;
  }
  ssize_t written = write(fd, record, (size_t)n);
  close(fd);
  return written == (ssize_t)n;
}

static void maybe_dump_key_from_pbkdf2(const char *password, size_t password_len,
                                       const uint8_t *salt, size_t salt_len, uint32_t rounds,
                                       CCPseudoRandomAlgorithm prf) {
  if (!password || password_len == 0 || !salt || salt_len != 16) {
    return;
  }

  char key_hex[65];
  bool has_key = false;
  bool is_raw_pass_len = (password_len == 32);
  if (password_len == 32) {
    hex_encode((const uint8_t *)password, 32, key_hex, sizeof(key_hex));
    has_key = true;
  } else if (password_len == 64 && normalize_hex_64(password, key_hex)) {
    has_key = true;
  }
  if (!has_key) {
    return;
  }

  pthread_mutex_lock(&g_mutex);
  load_manifest_locked();
  for (size_t i = 0; i < g_entries_len; i++) {
    struct db_salt_entry *entry = &g_entries[i];
    if (rounds > 2 && memcmp(salt, entry->salt, 16) == 0) {
      if (!entry->captured_passphrase) {
        if (append_key_line(entry->rel_path, "passphrase", key_hex)) {
          entry->captured_passphrase = true;
          log_line("[hit] pbkdf2 passphrase db=%s rounds=%u prf=%d", entry->rel_path, rounds,
                   (int)prf);
        }
      }
    } else if (is_raw_pass_len && rounds <= 2 && memcmp(salt, entry->mac_salt, 16) == 0) {
      if (!entry->captured_raw) {
        if (append_key_line(entry->rel_path, "raw", key_hex)) {
          entry->captured_raw = true;
          log_line("[hit] pbkdf2 raw db=%s rounds=%u prf=%d", entry->rel_path, rounds, (int)prf);
        }
      }
    }
  }
  pthread_mutex_unlock(&g_mutex);
}

static void maybe_dump_sqlite_key(sqlite3 *db, const char *zDbName, const void *pKey, int nKey) {
  if (!db || !pKey || nKey <= 0 || !sqlite3_db_filename_fn) {
    return;
  }
  const char *db_name = (zDbName && zDbName[0]) ? zDbName : "main";
  const char *filename = sqlite3_db_filename_fn(db, db_name);
  if (!filename || !filename[0]) {
    return;
  }

  char key_hex[65];
  const char *mode = NULL;
  if (nKey == 32) {
    hex_encode((const uint8_t *)pKey, 32, key_hex, sizeof(key_hex));
    mode = "raw";
  } else if (nKey == 64 && normalize_hex_64((const char *)pKey, key_hex)) {
    mode = "passphrase";
  } else {
    return;
  }

  pthread_mutex_lock(&g_mutex);
  load_manifest_locked();
  for (size_t i = 0; i < g_entries_len; i++) {
    struct db_salt_entry *entry = &g_entries[i];
    if (!ends_with_rel_path(filename, entry->rel_path)) {
      continue;
    }
    bool *flag = (strcmp(mode, "raw") == 0) ? &entry->captured_raw : &entry->captured_passphrase;
    if (!*flag) {
      if (append_key_line(entry->rel_path, mode, key_hex)) {
        *flag = true;
        log_line("[hit] sqlite3_key mode=%s db=%s", mode, entry->rel_path);
      }
    }
  }
  pthread_mutex_unlock(&g_mutex);
}

static int hook_sqlite3_key(sqlite3 *db, const void *pKey, int nKey) {
  maybe_dump_sqlite_key(db, "main", pKey, nKey);
  int (*fn)(sqlite3 *, const void *, int) = orig_sqlite3_key;
  if (!fn) {
    fn = (int (*)(sqlite3 *, const void *, int))dlsym(RTLD_DEFAULT, "sqlite3_key");
  }
  return fn ? fn(db, pKey, nKey) : SQLITE_OK;
}

static int hook_sqlite3_key_v2(sqlite3 *db, const char *zDbName, const void *pKey, int nKey) {
  maybe_dump_sqlite_key(db, zDbName, pKey, nKey);
  int (*fn)(sqlite3 *, const char *, const void *, int) = orig_sqlite3_key_v2;
  if (!fn) {
    fn = (int (*)(sqlite3 *, const char *, const void *, int))dlsym(RTLD_DEFAULT, "sqlite3_key_v2");
  }
  return fn ? fn(db, zDbName, pKey, nKey) : SQLITE_OK;
}

static int hook_CCKeyDerivationPBKDF(CCPBKDFAlgorithm algorithm, const char *password,
                                     size_t passwordLen, const uint8_t *salt, size_t saltLen,
                                     CCPseudoRandomAlgorithm prf, uint32_t rounds,
                                     uint8_t *derivedKey, size_t derivedKeyLen) {
  if (algorithm == kCCPBKDF2 && saltLen == 16) {
    maybe_dump_key_from_pbkdf2(password, passwordLen, salt, saltLen, rounds, prf);
  }
  int (*fn)(CCPBKDFAlgorithm, const char *, size_t, const uint8_t *, size_t,
            CCPseudoRandomAlgorithm, uint32_t, uint8_t *, size_t) = orig_CCKeyDerivationPBKDF;
  if (!fn) {
    fn = (int (*)(CCPBKDFAlgorithm, const char *, size_t, const uint8_t *, size_t,
                  CCPseudoRandomAlgorithm, uint32_t, uint8_t *, size_t))dlsym(
        RTLD_DEFAULT, "CCKeyDerivationPBKDF");
  }
  return fn ? fn(algorithm, password, passwordLen, salt, saltLen, prf, rounds, derivedKey,
                 derivedKeyLen)
            : -1;
}

__attribute__((constructor)) static void init_key_dumper(void) {
  sqlite3_db_filename_fn =
      (const char *(*)(sqlite3 *, const char *))dlsym(RTLD_DEFAULT, "sqlite3_db_filename");

  pthread_mutex_lock(&g_mutex);
  load_manifest_locked();
  pthread_mutex_unlock(&g_mutex);

  struct rebinding binds[] = {
      {"sqlite3_key", (void *)hook_sqlite3_key, (void **)&orig_sqlite3_key},
      {"sqlite3_key_v2", (void *)hook_sqlite3_key_v2, (void **)&orig_sqlite3_key_v2},
      {"CCKeyDerivationPBKDF", (void *)hook_CCKeyDerivationPBKDF,
       (void **)&orig_CCKeyDerivationPBKDF},
  };
  rebind_symbols(binds, sizeof(binds) / sizeof(binds[0]));

  log_line("[init] wxkit key_dumper loaded (prog=%s pbkdf2=%p sqlite3_key=%p sqlite3_key_v2=%p)",
           getprogname(), (void *)orig_CCKeyDerivationPBKDF, (void *)orig_sqlite3_key,
           (void *)orig_sqlite3_key_v2);
}
