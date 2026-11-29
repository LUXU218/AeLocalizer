/* 宿主身份辅助库:在 AE 进程内返回 {pid, creationTime, image},供 jsx 校验请求确实落在目标 AE。
   移植自 After-Effects-Plugin-Localizer(MIT License,Copyright (c) 2026 verse)。 */
/* ExtendScript identity and Windows script relay support. */
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <stdlib.h>
#include <stdio.h>
#include <wchar.h>
typedef struct {union {long integer;double number;char *string;void *object;} data;long type,filler;} TaggedData;
#define API __declspec(dllexport)

static const wchar_t relay_deadline[] = L"AeLocalizer.ScriptRelay.RestoreUntil";

static LRESULT CALLBACK preserve_window(int code, WPARAM window, LPARAM details) {
    if (code == HCBT_MINMAX && (InSendMessageEx(NULL) & ISMEX_SEND)) {
        HWND hwnd = (HWND)window;
        UINT command = LOWORD(details);
        ULONGLONG expires = (ULONG_PTR)GetPropW(hwnd, relay_deadline);
        /* The command-line relay asks the editor to restore before executing the script.
           A restore from the editor's own system menu does not arrive in a sent message. */
        if (expires > GetTickCount64() && !IsIconic(hwnd)
                && (command == SW_RESTORE || command == SW_SHOWNORMAL))
            return 1;
    }
    return CallNextHookEx(NULL, code, window, details);
}

API HHOOK begin_window_guard(HWND hwnd, DWORD pid, DWORD duration_ms) {
    DWORD owner = 0;
    DWORD thread = GetWindowThreadProcessId(hwnd, &owner);
    wchar_t class_name[64];
    static const wchar_t editor_prefix[] = L"AE_CApplication_";
    if (!thread || owner != pid || !IsWindowVisible(hwnd)
            || !GetClassNameW(hwnd, class_name, ARRAYSIZE(class_name))
            || wcsncmp(class_name, editor_prefix, ARRAYSIZE(editor_prefix) - 1) != 0) {
        SetLastError(ERROR_INVALID_WINDOW_HANDLE);
        return NULL;
    }
    ULONGLONG now = GetTickCount64();
    if ((ULONG_PTR)GetPropW(hwnd, relay_deadline) > now) {
        SetLastError(ERROR_BUSY);
        return NULL;
    }
    HMODULE module;
    if (!GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS
                             | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                            (LPCWSTR)preserve_window, &module))
        return NULL;
    if (!SetPropW(hwnd, relay_deadline, (HANDLE)(ULONG_PTR)(now + duration_ms)))
        return NULL;
    HHOOK hook = SetWindowsHookExW(WH_CBT, preserve_window, module, thread);
    if (!hook) {
        DWORD error = GetLastError();
        RemovePropW(hwnd, relay_deadline);
        SetLastError(error);
    }
    return hook;
}

API void end_window_guard(HWND hwnd, DWORD pid, HHOOK hook) {
    DWORD owner = 0;
    GetWindowThreadProcessId(hwnd, &owner);
    if (owner == pid) RemovePropW(hwnd, relay_deadline);
    UnhookWindowsHookEx(hook);
}

API long ESGetVersion(void){return 1;}
API char *ESInitialize(TaggedData *a,long n){(void)a;(void)n;return "identity";}
API void ESTerminate(void){}
API void ESFreeMem(void *p){free(p);}
API long identity(TaggedData *a,long n,TaggedData *out){
    (void)a;(void)n;wchar_t path[32768];FILETIME c,e,k,u;
    DWORD length=GetModuleFileNameW(NULL,path,32768);
    if(!length||length>=32768||!GetProcessTimes(GetCurrentProcess(),&c,&e,&k,&u))return 32;
    char *json=malloc(200000);if(!json)return 32;
    int pos=sprintf(json,"{\"pid\":%lu,\"creationTime\":\"%08lx%08lx\",\"image\":\"",GetCurrentProcessId(),c.dwHighDateTime,c.dwLowDateTime);
    for(int i=0;path[i];i++)pos+=sprintf(json+pos,"\\u%04x",(unsigned)path[i]);
    sprintf(json+pos,"\"}");out->type=4;out->data.string=json;return 0;
}
