/*
 * Copyright (c) 2025 OceanBase.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

#define USING_LOG_PREFIX SERVER

#ifdef WITH_COVERAGE
#include <stdio.h>
#include <inttypes.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
// Point the coverage runtime at <base_dir>/seekdb.profraw (continuous) from a priority-101
// constructor, which runs before the runtime's own initializer, so counters go straight there
// and no default.profraw is ever created.
extern "C" void __llvm_profile_set_filename(const char *);
__attribute__((constructor(101)))
static void seekdb_cov_init_profile_file(int argc, char **argv)
{
  const char *base = ".";
  for (int i = 1; i < argc; ++i) {
    if (strncmp(argv[i], "--base-dir=", 11) == 0) { base = argv[i] + 11; break; }
    if (strcmp(argv[i], "--base-dir") == 0 && i + 1 < argc) { base = argv[i + 1]; break; }
  }
  char abs_base[1024];
  if (base[0] == '/') {
    snprintf(abs_base, sizeof(abs_base), "%s", base);
  } else {
    char cwd[1024] = {0};
    (void)ob_getcwd_utf8(cwd, sizeof(cwd));
    snprintf(abs_base, sizeof(abs_base), "%s/%s", cwd, base);
  }
  char val[1100];
  snprintf(val, sizeof(val), "%s/seekdb%%c.profraw", abs_base);
  __llvm_profile_set_filename(val);
  fprintf(stderr, "Coverage: set_filename('%s')\n", val);
}
#endif

#include "lib/alloc/ob_malloc_allocator.h"
#include "lib/allocator/ob_malloc.h"
#include "lib/file/path_operations.h"
#include "lib/utility/ob_platform_io.h"
#include "lib/oblog/ob_log.h"
#include "lib/oblog/ob_warning_buffer.h"
#include "lib/utility/ob_common_utility.h"
#include "lib/utility/ob_defer.h"
#include "observer/ob_command_line_parser.h"
#include "observer/ob_server.h"
#include "share/ob_encryption_util.h"
#include "observer/ob_server_utils.h"
#include "observer/ob_signal_handle.h"
#include "share/config/ob_server_config.h"
#include "share/ob_version.h"
#include "storage/tmp_file/tmp_file_service.h"
#include <stdlib.h>
#ifndef _WIN32
#include <getopt.h>
#include <sys/mman.h>
#include <unistd.h>
#endif
#if defined(__linux__)
#include <limits.h>
#include <sys/prctl.h>
#endif
#if defined(__linux__) && !defined(__ANDROID__)
#include <optional>
#include "rust/sql_nio.h"
#include "rust/startup_config.h"
#endif
#include <locale.h>
#ifdef __APPLE__
#include <stdlib.h> // malloc.h is not available on macOS, use stdlib.h instead
#include <mach-o/dyld.h> // for _NSGetExecutablePath
#else
#include <malloc.h>
#endif
#ifndef _WIN32
#include <sys/time.h>
#include <sys/resource.h>
#endif
#ifdef _WIN32
#include <windows.h>
#include <shellapi.h>
#pragma comment(lib, "shell32.lib")
#include "observer/ob_win_service.h"
extern "C" void win32_trace(const char *msg) {
  HANDLE h = GetStdHandle(STD_ERROR_HANDLE);
  DWORD written;
  WriteFile(h, msg, (DWORD)strlen(msg), &written, NULL);
}
#include <signal.h>
#pragma init_seg(compiler)

// dbghelp types/functions loaded dynamically to avoid dbghelp.h header
// compatibility issues with clang-cl (missing IN/OUT macros).
enum { AddrModeFlat = 3 };
#ifndef SYMOPT_UNDNAME
#define SYMOPT_UNDNAME       0x00000002
#define SYMOPT_DEFERRED_LOADS 0x00000004
#define SYMOPT_LOAD_LINES    0x00000010
#endif
#ifndef IMAGE_FILE_MACHINE_AMD64
#define IMAGE_FILE_MACHINE_AMD64 0x8664
#endif
typedef struct _tagADDRESS64 {
  DWORD64 Offset;
  WORD Segment;
  DWORD Mode; // ADDRESS_MODE
} ADDRESS64;
typedef struct _STACKFRAME64 {
  ADDRESS64 AddrPC;
  ADDRESS64 AddrReturn;
  ADDRESS64 AddrFrame;
  ADDRESS64 AddrStack;
  ADDRESS64 AddrBStore;
  PVOID FuncTableEntry;
  DWORD64 Params[4];
  BOOL Far;
  BOOL Virtual;
  DWORD64 Reserved[3];
  // KdHelp64 omitted - zero-init is fine
  BYTE _KdHelp[128];
} STACKFRAME64;
typedef struct _SYMBOL_INFO {
  ULONG SizeOfStruct;
  ULONG TypeIndex;
  ULONG64 Reserved[2];
  ULONG Index;
  ULONG Size;
  ULONG64 ModBase;
  ULONG Flags;
  ULONG64 Value;
  ULONG64 Address;
  ULONG Register;
  ULONG Scope;
  ULONG Tag;
  ULONG NameLen;
  ULONG MaxNameLen;
  CHAR Name[1];
} SYMBOL_INFO;
typedef BOOL (WINAPI *StackWalk64Fn)(DWORD, HANDLE, HANDLE, STACKFRAME64*, PVOID,
  PVOID, PVOID, PVOID, PVOID);
typedef BOOL (WINAPI *SymInitializeFn)(HANDLE, PCSTR, BOOL);
typedef BOOL (WINAPI *SymCleanupFn)(HANDLE);
typedef DWORD (WINAPI *SymSetOptionsFn)(DWORD);
typedef BOOL (WINAPI *SymFromAddrFn)(HANDLE, DWORD64, DWORD64*, SYMBOL_INFO*);
typedef PVOID (WINAPI *SymFunctionTableAccess64Fn)(HANDLE, DWORD64);
typedef DWORD64 (WINAPI *SymGetModuleBase64Fn)(HANDLE, DWORD64);


static volatile LONG g_crash_count = 0;
static volatile LONG g_bg_crash_count = 0;
static DWORD g_main_thread_id = 0;

static LONG WINAPI win32_vectored_handler(EXCEPTION_POINTERS *ep) {
  DWORD code = ep->ExceptionRecord->ExceptionCode;
  if (code != 0xC0000005 && code != 0xC0000096 && code != 0xC000001D &&
      code != 0xC0000028 && code != 0x80000003) {
    return EXCEPTION_CONTINUE_SEARCH;
  }
  LONG crash_seq = InterlockedIncrement(&g_crash_count);
  char buf[16384];
  DWORD tid = GetCurrentThreadId();
  BOOL is_main = (tid == g_main_thread_id);
  int n = snprintf(buf, sizeof(buf),
    "[WIN32-TRACE] Vectored exception #%" PRId64 ": code=0x%08" PRIX64 " addr=0x%p tid=%" PRIu64 "%s\r\n",
    crash_seq, code, (void*)ep->ExceptionRecord->ExceptionAddress, tid,
    is_main ? " (MAIN)" : " (bg-thread)");
  if (code == 0xC0000005 && ep->ExceptionRecord->NumberParameters >= 2) {
    const char *op = (ep->ExceptionRecord->ExceptionInformation[0] == 0) ? "READ" :
                     (ep->ExceptionRecord->ExceptionInformation[0] == 1) ? "WRITE" : "DEP";
    n += snprintf(buf + n, sizeof(buf) - n,
      "  AccessViolation: %s at 0x%p\r\n", op,
      (void*)ep->ExceptionRecord->ExceptionInformation[1]);
  }
  CONTEXT *ctx = ep->ContextRecord;
  uintptr_t exe_base = (uintptr_t)GetModuleHandleA(NULL);
  uintptr_t rva = (uintptr_t)ctx->Rip - exe_base;
  n += snprintf(buf + n, sizeof(buf) - n,
    "  Rip=0x%p RVA=0x%llX Rsp=0x%p Rbp=0x%p\r\n",
    (void*)ctx->Rip, (unsigned long long)rva, (void*)ctx->Rsp, (void*)ctx->Rbp);

  HMODULE hMod = NULL;
  char modname[MAX_PATH] = {0};
  if (GetModuleHandleExA(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS |
                         GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                         (LPCSTR)ctx->Rip, &hMod) && hMod) {
    GetModuleFileNameA(hMod, modname, sizeof(modname));
    uintptr_t mod_rva = (uintptr_t)ctx->Rip - (uintptr_t)hMod;
    n += snprintf(buf + n, sizeof(buf) - n,
      "  Module: %s + 0x%llX\r\n", modname, (unsigned long long)mod_rva);
  }
  {
    HMODULE hDbgHlp = LoadLibraryA("dbghelp.dll");
    auto pStackWalk64 = hDbgHlp ? (StackWalk64Fn)GetProcAddress(hDbgHlp, "StackWalk64") : nullptr;
    auto pSymInit = hDbgHlp ? (SymInitializeFn)GetProcAddress(hDbgHlp, "SymInitialize") : nullptr;
    auto pSymCleanup = hDbgHlp ? (SymCleanupFn)GetProcAddress(hDbgHlp, "SymCleanup") : nullptr;
    auto pSymSetOpts = hDbgHlp ? (SymSetOptionsFn)GetProcAddress(hDbgHlp, "SymSetOptions") : nullptr;
    auto pSymFromAddr = hDbgHlp ? (SymFromAddrFn)GetProcAddress(hDbgHlp, "SymFromAddr") : nullptr;
    auto pSymFTA64 = hDbgHlp ? (SymFunctionTableAccess64Fn)GetProcAddress(hDbgHlp, "SymFunctionTableAccess64") : nullptr;
    auto pSymGMB64 = hDbgHlp ? (SymGetModuleBase64Fn)GetProcAddress(hDbgHlp, "SymGetModuleBase64") : nullptr;

    if (pStackWalk64 && pSymInit && pSymCleanup && pSymSetOpts && pSymFTA64 && pSymGMB64) {
      n += snprintf(buf + n, sizeof(buf) - n, "  StackWalk64 backtrace:\r\n");
      HANDLE hProcess = GetCurrentProcess();
      HANDLE hThread = GetCurrentThread();
      pSymSetOpts(SYMOPT_UNDNAME | SYMOPT_DEFERRED_LOADS | SYMOPT_LOAD_LINES);
      pSymInit(hProcess, NULL, TRUE);

      STACKFRAME64 sf = {};
      sf.AddrPC.Offset = ctx->Rip;
      sf.AddrPC.Mode = AddrModeFlat;
      sf.AddrFrame.Offset = ctx->Rbp;
      sf.AddrFrame.Mode = AddrModeFlat;
      sf.AddrStack.Offset = ctx->Rsp;
      sf.AddrStack.Mode = AddrModeFlat;

      for (int fi = 0; fi < 32 && n < (int)sizeof(buf) - 256; fi++) {
        if (!pStackWalk64(IMAGE_FILE_MACHINE_AMD64, hProcess, hThread, &sf, ctx,
                         NULL, (PVOID)pSymFTA64, (PVOID)pSymGMB64, NULL)) {
          break;
        }
        DWORD64 addr = sf.AddrPC.Offset;
        if (addr == 0) break;

        char sym_buf[sizeof(SYMBOL_INFO) + 256];
        SYMBOL_INFO *sym = (SYMBOL_INFO *)sym_buf;
        memset(sym_buf, 0, sizeof(sym_buf));
        sym->SizeOfStruct = sizeof(SYMBOL_INFO);
        sym->MaxNameLen = 255;
        DWORD64 displacement = 0;

        HMODULE frame_mod = NULL;
        char frame_modname[MAX_PATH] = {0};
        uintptr_t frame_mod_offset = 0;
        if (GetModuleHandleExA(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS |
                               GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                               (LPCSTR)addr, &frame_mod) && frame_mod) {
          GetModuleFileNameA(frame_mod, frame_modname, sizeof(frame_modname));
          frame_mod_offset = addr - (uintptr_t)frame_mod;
        }

        if (pSymFromAddr && pSymFromAddr(hProcess, addr, &displacement, sym)) {
          n += snprintf(buf + n, sizeof(buf) - n,
            "    #%02d 0x%p %s+0x%llX", fi, (void*)addr, sym->Name, (unsigned long long)displacement);
        } else {
          const char *short_mod = strrchr(frame_modname, '\\');
          short_mod = short_mod ? short_mod + 1 : frame_modname;
          n += snprintf(buf + n, sizeof(buf) - n,
            "    #%02d 0x%p (%s+0x%llX)", fi, (void*)addr, short_mod, (unsigned long long)frame_mod_offset);
        }
        if (frame_mod && frame_mod == GetModuleHandleA(NULL)) {
          n += snprintf(buf + n, sizeof(buf) - n, " [RVA=0x%llX]", (unsigned long long)(addr - exe_base));
        }
        n += snprintf(buf + n, sizeof(buf) - n, "\r\n");
      }
      pSymCleanup(hProcess);
    } else {
      n += snprintf(buf + n, sizeof(buf) - n, "  StackWalk64: dbghelp.dll functions not available\r\n");
    }
  }
  {
    n += snprintf(buf + n, sizeof(buf) - n, "  Stack scan (RVAs):");
    uintptr_t rsp_val = (uintptr_t)ctx->Rsp;
    for (int fi = 0; fi < 64 && n < (int)sizeof(buf) - 64; fi++) {
      uintptr_t *slot = (uintptr_t *)(rsp_val + fi * 8);
      __try {
        uintptr_t val = *slot;
        if (val >= exe_base && val < exe_base + 0x20000000ULL) {
          n += snprintf(buf + n, sizeof(buf) - n, " [sp+%d]=0x%llX",
            fi * 8, (unsigned long long)(val - exe_base));
        }
      } __except(EXCEPTION_EXECUTE_HANDLER) { break; }
    }
    n += snprintf(buf + n, sizeof(buf) - n, "\r\n");
  }
  win32_trace(buf);

  if (IsDebuggerPresent()) {
    win32_trace("[WIN32-TRACE] Debugger attached, passing exception to debugger.\r\n");
    return EXCEPTION_CONTINUE_SEARCH;
  }

  if (is_main) {
    win32_trace("[WIN32-TRACE] Main thread crash, terminating.\r\n");
    TerminateProcess(GetCurrentProcess(), 3);
  }

  LONG bg_seq = InterlockedIncrement(&g_bg_crash_count);
  {
    char msg2[256];
    snprintf(msg2, sizeof(msg2),
      "[WIN32-TRACE] Background thread crash #%" PRId64 ", terminating process to avoid corruption.\r\n",
      bg_seq);
    win32_trace(msg2);
  }
  TerminateProcess(GetCurrentProcess(), 3);
  return EXCEPTION_CONTINUE_SEARCH;
}
static struct Win32EarlyInit {
  Win32EarlyInit() {
    g_main_thread_id = GetCurrentThreadId();
    AddVectoredExceptionHandler(1, win32_vectored_handler);
    SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX);
  }
} g_win32_early_init;

void ob_abort(void) {
  char buf[512];
  int n = snprintf(buf, sizeof(buf),
    "[WIN32] ob_abort() called. lbt: %s\r\n",
    oceanbase::common::lbt());
  win32_trace(buf);
  abort();
}
#endif
// easy complains in compiling if put the right position.
#ifdef __APPLE__
// macOS doesn't have link.h, provide stub definitions
#include <dlfcn.h>
#include <stdint.h>
// Simplified stub structure for macOS (not using ELF types)
struct dl_phdr_info {
  uintptr_t dlpi_addr;  // Base address of object
  const char *dlpi_name; // (Null-terminated) name of object
  const void *dlpi_phdr; // Pointer to array of program headers (stub)
  uint16_t dlpi_phnum; // # of items in dlpi_phdr
};
// Stub implementation of dl_iterate_phdr for macOS
static int dl_iterate_phdr(int (*callback)(struct dl_phdr_info *info, size_t size, void *data), void *data) {
  (void)callback;
  (void)data;
  // macOS doesn't support dl_iterate_phdr, return 0 (no error but no iterations)
  return 0;
}
#elif defined(_WIN32)
// Windows doesn't have link.h, provide stub definitions
#include <stdint.h>
struct dl_phdr_info {
  uintptr_t dlpi_addr;
  const char *dlpi_name;
  const void *dlpi_phdr;
  uint16_t dlpi_phnum;
};
static int dl_iterate_phdr(int (*callback)(struct dl_phdr_info *info, size_t size, void *data), void *data) {
  (void)callback;
  (void)data;
  return 0;
}
#else
#include <link.h>
#include <dlfcn.h>
#endif

#if defined(__linux__)
#ifndef PR_SET_THP_DISABLE
#define PR_SET_THP_DISABLE 41
#endif

static void disable_hugepage_for_self_text()
{
  (void)prctl(PR_SET_THP_DISABLE, 1, 0, 0, 0);

  char exe_path[PATH_MAX] = {0};
  const ssize_t exe_len = readlink("/proc/self/exe", exe_path, sizeof(exe_path) - 1);
  if (exe_len <= 0) {
    return;
  }
  exe_path[exe_len] = '\0';

  FILE *maps = fopen("/proc/self/maps", "r");
  if (maps == nullptr) {
    return;
  }

  char line[4096];
  while (fgets(line, sizeof(line), maps) != nullptr) {
    unsigned long start = 0;
    unsigned long end = 0;
    char perms[8] = {0};
    char path[PATH_MAX] = {0};
    const int fields = sscanf(line, "%" PRIx64 "-%" PRIx64 " %7s %*s %*s %*s %4095[^\n]",
                              &start, &end, perms, path);
    if (fields == 4 && start < end && perms[0] == 'r' && perms[2] == 'x'
        && 0 == strcmp(path, exe_path)) {
      (void)madvise(reinterpret_cast<void *>(start), end - start, MADV_NOHUGEPAGE);
    }
  }
  fclose(maps);
}
#endif

using namespace oceanbase::obsys;
using namespace oceanbase;
using namespace oceanbase::lib;
using namespace oceanbase::common;
using namespace oceanbase::observer;
using namespace oceanbase::share;
using namespace oceanbase::omt;

#define MPRINT(format, ...) fprintf(stderr, format "\n", ##__VA_ARGS__)
#define MPRINTx(format, ...)                                                   \
  MPRINT(format, ##__VA_ARGS__);                                               \
  exit(1)

#if !defined(__linux__) || defined(__ANDROID__)
const char LOG_DIR[] = "log";
const char PID_DIR[] = "run";
const char CONF_DIR[] = "etc";
#endif

#if defined(__linux__) && !defined(__ANDROID__)
static int apply_launch_options(config::LaunchOptions &launch, ObServerOptions &opts)
{
  int ret = OB_SUCCESS;
  if (launch.action == config::LaunchAction::Help) {
    ObCommandLineParser{}.print_help();
    exit(0);
  } else if (launch.action == config::LaunchAction::Version) {
    ObCommandLineParser::print_version();
    exit(0);
  } else if (launch.action == config::LaunchAction::Error) {
    MPRINT("Failed to parse command line arguments: %s", launch.error.c_str());
    return OB_INVALID_ARGUMENT;
  }
  opts.port_ = launch.port;
  opts.nodaemon_ = launch.foreground;
  opts.use_ipv6_ = launch.ipv6;
  opts.embedded_ = launch.embedded;
  opts.initialize_ = launch.initialize;
  opts.log_level_specified_ = launch.log_level_specified;
  if (launch.log_level_specified &&
      OB_SUCCESS != OB_LOGGER.level_str2int(launch.log_level.c_str(), opts.log_level_)) {
    MPRINT("Invalid log level. Back to default log level.");
    opts.log_level_ = DEFAULT_LOG_LEVEL;
  }
  const auto path = [](const rust::Vec<uint8_t> &input, ObSqlString &output) -> int {
    return input.empty() ? OB_SUCCESS : output.assign(
        reinterpret_cast<const char *>(input.data()), input.size());
  };
  if (OB_FAIL(path(launch.base_dir, opts.base_dir_))) {
  } else if (OB_FAIL(path(launch.data_dir, opts.data_dir_))) {
  } else if (OB_FAIL(path(launch.redo_dir, opts.redo_dir_))) {
  } else if (!launch.role.empty() && OB_FAIL(opts.role_.assign(launch.role.c_str()))) {
  } else {
    const auto settings = [](const rust::Vec<config::LaunchSetting> &input,
                             ObServerOptions::KeyValueArray &output) {
      int status = OB_SUCCESS;
      for (const auto &setting : input) {
        status = output.push_back({
            ObString(setting.name.size(), setting.name.data()),
            ObString(setting.value.size(), setting.value.data())});
        if (status != OB_SUCCESS) {
          break;
        }
      }
      return status;
    };
    if (OB_FAIL(settings(launch.parameters, opts.parameters_))) {
    } else if (OB_FAIL(settings(launch.variables, opts.variables_))) {
    }
  }
  return ret;
}
#else
static int parse_args(int argc, char *argv[], ObServerOptions &opts)
{
  int ret = OB_SUCCESS;

  ObCommandLineParser parser;
  bool config_file_exists = false;

  // Parse arguments and write the results directly into opts
  if (OB_FAIL(parser.parse_args(argc, argv, opts))) {
    MPRINT("Failed to parse command line arguments, ret=%d", ret);
  } else if (OB_FAIL(path_operations::create_full_path(opts.base_dir_.ptr()))) {
    MPRINT("Failed to create base dir. path='%s', system error=%s", opts.base_dir_.ptr(), strerror(errno));
  } else if (OB_FAIL(path_operations::to_absolute_path(opts.base_dir_))) {
  }

  return ret;
}
#endif

static int callback(struct dl_phdr_info *info, size_t size, void *data)
{
  UNUSED(size);
  UNUSED(data);
  if (OB_ISNULL(info)) {
    LOG_ERROR_RET(OB_INVALID_ARGUMENT, "invalid argument", K(info));
  } else {
    _LOG_INFO("name=%s (%d segments)", info->dlpi_name, info->dlpi_phnum);
#if defined(__APPLE__) || defined(_WIN32)
    // macOS/Windows stub: dlpi_phdr is const void* and cannot be accessed
#else
    for (int j = 0; j < info->dlpi_phnum; j++) {
      if (NULL != info->dlpi_phdr) {
        _LOG_INFO(
            "\t\t header %2d: address=%10p",
            j,
            (void *)(info->dlpi_addr + info->dlpi_phdr[j].p_vaddr));
      }
    }
#endif
  }
  return 0;
}

#ifndef _WIN32
static void print_limit(const char *name, const int resource)
{
  struct rlimit limit;
  if (0 == getrlimit(resource, &limit)) {
    if (RLIM_INFINITY == limit.rlim_cur) {
      _OB_LOG(INFO, "[%s] %-24s = %s", __func__, name, "unlimited");
    } else {
      _OB_LOG(INFO, "[%s] %-24s = %" PRId64 "", __func__, name, limit.rlim_cur);
    }
  }
}

static void print_all_limits()
{
  OB_LOG(INFO, "============= *begin server limit report * =============");
  print_limit("RLIMIT_CORE",RLIMIT_CORE);
  print_limit("RLIMIT_CPU",RLIMIT_CPU);
  print_limit("RLIMIT_DATA",RLIMIT_DATA);
  print_limit("RLIMIT_FSIZE",RLIMIT_FSIZE);
#ifdef __APPLE__
  // RLIMIT_LOCKS is not available on macOS
#else
  print_limit("RLIMIT_LOCKS",RLIMIT_LOCKS);
#endif
  print_limit("RLIMIT_MEMLOCK",RLIMIT_MEMLOCK);
  print_limit("RLIMIT_NOFILE",RLIMIT_NOFILE);
  print_limit("RLIMIT_NPROC",RLIMIT_NPROC);
  print_limit("RLIMIT_STACK",RLIMIT_STACK);
  OB_LOG(INFO, "============= *stop server limit report* ===============");
}
#else
static void print_all_limits()
{
  (void)0;  // rlimit/getrlimit not available on Windows
}
#endif

#if !defined(__linux__) || defined(__ANDROID__)
static int check_uid_before_start(const char *dir_path)
{
#ifdef _WIN32
  (void)dir_path;
  return OB_SUCCESS;  // skip uid check on Windows
#else
  int ret = OB_SUCCESS;
  uid_t current_uid = UINT_MAX;
#ifdef __APPLE__
  struct stat dir_info;
#else
  struct stat64 dir_info;
#endif

  current_uid = getuid();
#ifdef __APPLE__
  if (0 != ::stat(dir_path, &dir_info)) {
#else
  if (0 != ::stat64(dir_path, &dir_info)) {
#endif
    /* do nothing */
  } else {
    if (current_uid != dir_info.st_uid) {
      ret = OB_FILE_OR_DIRECTORY_PERMISSION_DENIED;
      MPRINT("ERROR: current user(uid=%u) that starts seekdb is not the same with the original one(uid=%u), seekdb starts failed!",
              current_uid, dir_info.st_uid);
    }
  }

  return ret;
#endif
}
#endif

int inner_main(int argc, char *argv[])
{
#if defined(__APPLE__) && defined(OB_HAVE_BUNDLED_JEMALLOC) && !defined(OB_USE_ASAN)
  if (!configure_darwin_malloc_zone()) {
    MPRINT("Failed to configure the bundled jemalloc macOS malloc zone.");
    return OB_ERR_UNEXPECTED;
  }
#endif
#if defined(_WIN32) || defined(__ANDROID__)
  snprintf(ob_get_tname(), OB_THREAD_NAME_BUF_LEN, "seekdb");
#else
  if (0 != pthread_getname_np(pthread_self(), ob_get_tname(), OB_THREAD_NAME_BUF_LEN)) {
    snprintf(ob_get_tname(), OB_THREAD_NAME_BUF_LEN, "seekdb");
  }
#endif
  int64_t memory_used = get_virtual_memory_used();

  ObCurTraceId::SeqGenerator::seed(ObTimeUtility::current_time());
  static const int  LOG_FILE_SIZE             = DEFAULT_LOG_FILE_SIZE_MB * 1024 * 1024;
  const char *const LOG_FILE_NAME             = "log/seekdb.log";
  int               ret                       = OB_SUCCESS;
#if defined(__linux__) && !defined(__ANDROID__)
  std::optional<rust::Box<oceanbase::nio::InstanceLeaseResult>> instance;
#else
  const char *const PID_FILE_NAME             = "run/seekdb.pid";
#endif

  MPRINT("Starting seekdb (%s %s %s) source revision %s.",
    OB_OCEANBASE_NAME, OB_SEEKDB_NAME, PACKAGE_VERSION, build_version());

#ifndef _WIN32
  // change signal mask first (POSIX only).
#if defined(__linux__) && !defined(__ANDROID__)
  const int shutdown_signal_error = oceanbase::nio::block_server_shutdown_signals();
  if (shutdown_signal_error != 0) {
    MPRINT("failed to block shutdown signals, errno=%d", shutdown_signal_error);
    return OB_ERR_UNEXPECTED;
  }
#endif
  if (OB_FAIL(ObSignalHandle::change_signal_mask())) {
    MPRINT("change signal mask failed, ret=%d", ret);
  }
#endif

  lib::ObMemAttr mem_attr("ObserverAlloc");
  ObServerOptions *opts = nullptr;
  if (OB_FAIL(ret)) {
  } else if (OB_ISNULL(opts = OB_NEW(ObServerOptions, mem_attr))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
    MPRINT("Failed to allocate memory for ObServerOptions.");
  }

  // no diagnostic info attach to main thread.
  ObDisableDiagnoseGuard disable_guard;
  setlocale(LC_ALL, "");
  // Set character classification type to C to avoid printf large string too
  // slow.
  setlocale(LC_CTYPE, "C");
  setlocale(LC_TIME, "en_US.UTF-8");
  setlocale(LC_NUMERIC, "en_US.UTF-8");

#if defined(__linux__) && !defined(__ANDROID__)
  // ServerOptions borrows the key/value strings during initialization.
  auto launch = OB_SUCC(ret) ? config::read_launch_options() : config::LaunchOptions{};
#endif
  if (OB_SUCC(ret)) {
    opts->log_level_ = DEFAULT_LOG_LEVEL;
#if defined(__linux__) && !defined(__ANDROID__)
    ret = apply_launch_options(launch, *opts);
#else
    ret = parse_args(argc, argv, *opts);
#endif
  }

#if defined(__linux__) && !defined(__ANDROID__)
  if (OB_SUCC(ret)) {
    const int error = oceanbase::nio::prepare_server_directory(
        {reinterpret_cast<const uint8_t *>(opts->base_dir_.ptr()),
         static_cast<size_t>(opts->base_dir_.length())});
    if (error != 0) {
      ret = error == EACCES ? OB_FILE_OR_DIRECTORY_PERMISSION_DENIED : OB_IO_ERROR;
    }
  }
#else
  if (OB_FAIL(ret)) {
  } else if (0 != ob_chdir_utf8(opts->base_dir_.ptr())) {
    ret = OB_ERR_UNEXPECTED;
    MPRINT("Failed to change working directory to base dir. path='%s', system error='%s'",
      opts->base_dir_.ptr(), strerror(errno));
  } else {
    MPRINT("Change working directory to base dir. path='%s'", opts->base_dir_.ptr());
    fprintf(stderr, "The log file is in the directory: '");
    fprintf(stderr, "%s", opts->base_dir_.ptr());
    if (opts->base_dir_.ptr()[opts->base_dir_.length() - 1] != '/') {
      fprintf(stderr, "/");
    }
    fprintf(stderr, "log/'\n");
  }

  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(check_uid_before_start(CONF_DIR))) {
    MPRINT("Fail check_uid_before_start, please use the initial user to start seekdb!");
  } else if (OB_FAIL(path_operations::create_full_path(PID_DIR))) {
    MPRINT("create pid dir fail: ./run/");
  } else if (OB_FAIL(path_operations::create_full_path(LOG_DIR))) {
    MPRINT("create log dir fail: ./log/");
  } else if (OB_FAIL(path_operations::create_full_path(CONF_DIR))) {
    MPRINT("create log dir fail: ./etc/");
  }
#endif
#if defined(__linux__) && !defined(__ANDROID__)
  if (OB_SUCC(ret)) {
    const bool detach = !opts->nodaemon_ && !opts->initialize_;
    if (detach) {
      MPRINT("The seekdb will be started as a daemon process. You can check the server status by client later.");
      MPRINT("    Start seekdb with --nodaemon if you don't want to start as a daemon process.");
    }
    instance.emplace(oceanbase::nio::lock_server_instance(detach));
    const auto error = (*instance)->lease_error();
    if (!error.empty()) {
      MPRINT("Failed to acquire the instance lock: %.*s", static_cast<int>(error.size()), error.data());
      ret = OB_IO_ERROR;
    } else if (detach) {
      reset_tid_cache();
    }
  }
#else
  if (OB_FAIL(ret)) {
  } else if (!opts->nodaemon_ && !opts->initialize_) {
    MPRINT("The seekdb will be started as a daemon process. You can check the server status by client later.");
    MPRINT("    Start seekdb with --nodaemon if you don't want to start as a daemon process.");
    if (OB_FAIL(start_daemon(PID_FILE_NAME))) {
      MPRINT("Start seekdb as a daemon failed. Did you started seekdb already?");
    }
  } else if (opts->nodaemon_) {
    if (OB_FAIL(start_daemon(PID_FILE_NAME, true/*skip_daemon*/))) {
      MPRINT("Start seekdb failed. Did you started seekdb already?");
    }
  }
#endif

  if (OB_FAIL(ret)) {
  } else {
    ObCurTraceId::set("Y0-0000000000000001-0-0");
    const char *syslog_file_info = ObServerUtils::build_syslog_file_info();
    OB_LOGGER.set_log_level(opts->log_level_);
    OB_LOGGER.set_max_file_size(LOG_FILE_SIZE);
    OB_LOGGER.set_new_file_info(syslog_file_info);
    OB_LOGGER.set_file_name(LOG_FILE_NAME, false/*no_redirect_flag*/);
    LOG_INFO("succ to init logger",
             "default file", LOG_FILE_NAME,
             "max_log_file_size", LOG_FILE_SIZE,
             "enable_async_log", OB_LOGGER.enable_async_log());
    if (0 == memory_used) {
      _LOG_INFO("Get virtual memory info failed");
    } else {
#ifdef _WIN32
      _LOG_INFO("Virtual memory : %15" PRId64 " byte", memory_used);
#else
      _LOG_INFO("Virtual memory : %'15" PRId64 " byte", memory_used);
#endif
    }
    // print in log file.
    LOG_INFO("Build basic information for each syslog file", "info", syslog_file_info);
    print_all_limits();
    dl_iterate_phdr(callback, NULL);

    // turn warn log on so that there's a observer.log.wf file which
    // records all WARN and ERROR logs in log directory.
    ObWarningBuffer::set_warn_log_on(true);
    if (OB_SUCC(ret)) {
      const bool initialize = opts->initialize_;
      lib::Worker worker;
      lib::Worker::set_worker_to_thread_local(&worker);
      ObServer &observer = ObServer::get_instance();
      LOG_INFO("seekdb starts", "seekdb_version", PACKAGE_NAME " " PACKAGE_VERSION, "embedded", opts->embedded_);
      if (OB_FAIL(observer.init(*opts))) {
      }
      OB_DELETE(ObServerOptions, mem_attr, opts);
      if (OB_FAIL(ret)) {
#if defined(__linux__) && !defined(__ANDROID__)
      } else if (OB_FAIL(observer.start(!initialize))) {
#else
      } else if (OB_FAIL(observer.start())) {
#endif
      }
#if defined(__linux__) && !defined(__ANDROID__)
      if (OB_SUCC(ret) && !initialize && !observer.is_stopped()) {
        oceanbase::nio::publish_server_ready();
      }
#endif
      if (initialize) {
        LOG_INFO("seekdb starts in initialize mode, exit now", K(initialize));
#if defined(__linux__) && !defined(__ANDROID__)
        if (OB_FAIL(ret)) {
          _exit(1);
        }
        observer.set_stop();
        if (OB_FAIL(observer.wait())) {
          _exit(1);
        }
        observer.destroy();
        return 0;
#else
        if (auto *tmp_files = observer.tmp_file_manager(); OB_NOT_NULL(tmp_files)) {
          tmp_files->shutdown();
        }
        _exit(OB_SUCC(ret) ? 0 : 1);
#endif
      }
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(observer.wait())) {
      }

      if (OB_FAIL(ret)) {
        _exit(1);
      }
      observer.destroy();
    }
#if !defined(__linux__) || defined(__ANDROID__)
    unlink(PID_FILE_NAME);
#endif
  }

  LOG_INFO("seekdb exits", "seekdb_version", PACKAGE_NAME " " PACKAGE_VERSION);
  return ret;
}

#ifdef _WIN32
static bool has_arg(int argc, char *argv[], const char *name)
{
  for (int i = 1; i < argc; i++) {
    if (strcmp(argv[i], name) == 0) return true;
  }
  return false;
}

static const char *get_arg_value(int argc, char *argv[], const char *name)
{
  for (int i = 1; i < argc; i++) {
    if (strcmp(argv[i], name) == 0 && i + 1 < argc && argv[i + 1][0] != '-') {
      return argv[i + 1];
    }
  }
  return nullptr;
}
#endif

#ifdef _WIN32
// MSVC converts the command line to the ANSI code page before calling `main`;
// every file name the server consumes is UTF-8, so rebuild argv from the wide
// command line once at process start. The converted copy lives for the whole
// process and is intentionally never freed.
static void convert_command_line_to_utf8(int &argc, char **&argv)
{
  int wide_argc = 0;
  LPWSTR *wide_argv = ::CommandLineToArgvW(::GetCommandLineW(), &wide_argc);
  if (NULL == wide_argv || wide_argc <= 0) {
    return;
  }
  char **utf8_argv = static_cast<char **>(
      ::calloc(static_cast<size_t>(wide_argc) + 1, sizeof(char *)));
  if (NULL == utf8_argv) {
    ::LocalFree(wide_argv);
    return;
  }
  bool converted = true;
  for (int i = 0; i < wide_argc && converted; ++i) {
    const int utf8_len = ::WideCharToMultiByte(CP_UTF8, 0, wide_argv[i], -1, NULL, 0, NULL, NULL);
    if (utf8_len <= 0) {
      converted = false;
    } else if (NULL == (utf8_argv[i] = static_cast<char *>(::malloc(utf8_len)))) {
      converted = false;
    } else if (0 == ::WideCharToMultiByte(CP_UTF8, 0, wide_argv[i], -1, utf8_argv[i],
                                          utf8_len, NULL, NULL)) {
      converted = false;
    }
  }
  ::LocalFree(wide_argv);
  if (!converted) {
    for (int i = 0; i < wide_argc; ++i) {
      ::free(utf8_argv[i]);
    }
    ::free(utf8_argv);
    return;
  }
  argc = wide_argc;
  argv = utf8_argv;
}
#endif

int main(int argc, char *argv[])
{
#ifdef _WIN32
  convert_command_line_to_utf8(argc, argv);
#endif
#if defined(__linux__)
  disable_hugepage_for_self_text();
#endif
#ifdef _WIN32
  ::oceanbase::common::g_ob_log_main_entered = true;
#endif
#ifdef _WIN32
  if (has_arg(argc, argv, "--install-service")) {
    return oceanbase::observer::ob_install_win_service(
        get_arg_value(argc, argv, "--install-service"), argc, argv);
  } else if (has_arg(argc, argv, "--remove-service")) {
    return oceanbase::observer::ob_remove_win_service(
        get_arg_value(argc, argv, "--remove-service"));
  }
#endif
  int ret = check_startup_stack("main thread");
  if (OB_SUCCESS != ret) {
    return ret;
  }
#ifdef _WIN32
  if (has_arg(argc, argv, "--service")) {
    return oceanbase::observer::ob_start_as_win_service(
        oceanbase::observer::OB_DEFAULT_SERVICE_NAME, inner_main, argc, argv);
  }
  ret = inner_main(argc, argv);
#else
  size_t stack_size = 1LL<<20;
  void *stack_addr = ::mmap(nullptr, stack_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  if (MAP_FAILED == stack_addr) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ret = CALL_WITH_NEW_STACK(inner_main(argc, argv), stack_addr, stack_size);
    if (-1 == ::munmap(stack_addr, stack_size)) {
      ret = OB_ERR_UNEXPECTED;
    }
  }
#endif
  return ret;
}
