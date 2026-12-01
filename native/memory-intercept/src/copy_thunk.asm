; Win64 call observers. P6 reports after memcpy returns. P1/P2 report the
; already completed copy before restoring entry state and tail-jumping to
; their original helpers with the original stack/return address. XSAVE64
; captures every installer-qualified enabled user-state component, including
; opmask/ZMM state. All scratch GPRs and flags are saved before mask/zero work.
EXTERN vd_copy_original:QWORD
EXTERN vd_ring_p1_original:QWORD
EXTERN vd_ring_p2_original:QWORD
EXTERN vd_copy_xsave:DWORD
EXTERN vd_copy_mask_low:DWORD
EXTERN vd_copy_mask_high:DWORD
EXTERN vd_copy_state_bytes:DWORD
EXTERN VdCopyHook_Report:PROC
EXTERN VdRingHook_Report:PROC

.code

VD_CALL_WRAPPER MACRO proc_name, original_symbol, role, dst_register, src_register, length_register
LOCAL save_legacy, report_copy, restore_legacy, restore_copy_gpr
proc_name PROC FRAME
    push rbp
    .pushreg rbp
    lea rsp, [rsp-0E00h]
    .allocstack 0E00h
    mov rbp, rsp
    .setframe rbp, 0
    IFDEF VD_COPY_HOOK_TESTING
        PUBLIC proc_name&_BeforeRdiSave
        proc_name&_BeforeRdiSave LABEL BYTE
    ENDIF
    ; RDI is callee-saved by the original Win64 functions. Describe its
    ; preservation here before the body repurposes it for extended state.
    mov [rsp+70h], rdi
    .savereg rdi, 70h
    .endprolog
    mov [rsp+20h], dst_register
    mov [rsp+28h], src_register
    mov [rsp+30h], length_register
    mov [rsp+38h], rcx
    mov [rsp+0D0h], rdx
    IF role EQ 0
        call qword ptr [original_symbol]
    ENDIF
    mov [rsp+40h], rax
    mov [rsp+48h], rcx
    mov [rsp+50h], rdx
    mov [rsp+58h], rbx
    mov [rsp+68h], rsi
    mov [rsp+78h], r8
    mov [rsp+80h], r9
    mov [rsp+88h], r10
    mov [rsp+90h], r11
    mov [rsp+98h], r12
    mov [rsp+0A0h], r13
    mov [rsp+0A8h], r14
    mov [rsp+0B0h], r15
    pushfq
    pop rax
    mov [rsp+0B8h], rax
    lea rdi, [rsp+13Fh]
    and rdi, -64
    IFDEF VD_COPY_HOOK_TESTING
        PUBLIC proc_name&_RdiClobbered
        proc_name&_RdiClobbered LABEL BYTE
    ENDIF
    mov [rsp+0C0h], rdi
    cld
    cmp dword ptr [vd_copy_xsave], 0
    je save_legacy
    ; XSAVE does not initialize all header/reserved bytes. Integer stores
    ; clear its bounded area without modifying vector/opmask/x87 state.
    xor eax, eax
    mov ecx, dword ptr [vd_copy_state_bytes]
    add ecx, 7
    shr ecx, 3
    rep stosq
    mov rdi, [rsp+0C0h]
    mov eax, dword ptr [vd_copy_mask_low]
    mov edx, dword ptr [vd_copy_mask_high]
    db 048h
    xsave [rdi]
    jmp report_copy
save_legacy:
    db 048h
    fxsave [rdi]
report_copy:
    IF role EQ 0
        mov rcx, [rsp+20h]
        mov rdx, [rsp+28h]
        mov r8, [rsp+30h]
        IFDEF VD_COPY_HOOK_TESTING
            PUBLIC proc_name&_BeforeReport
            proc_name&_BeforeReport LABEL BYTE
        ENDIF
        call VdCopyHook_Report
        IFDEF VD_COPY_HOOK_TESTING
            PUBLIC proc_name&_AfterReport
            proc_name&_AfterReport LABEL BYTE
        ENDIF
    ELSE
        mov rdx, [rsp+20h]
        mov r8, [rsp+28h]
        mov r9, [rsp+30h]
        mov rcx, role
        mov rax, [rsp+38h]
        mov [rsp+20h], rax
        mov rax, [rsp+0D0h]
        mov [rsp+28h], rax
        IFDEF VD_COPY_HOOK_TESTING
            PUBLIC proc_name&_BeforeReport
            proc_name&_BeforeReport LABEL BYTE
        ENDIF
        call VdRingHook_Report
        IFDEF VD_COPY_HOOK_TESTING
            PUBLIC proc_name&_AfterReport
            proc_name&_AfterReport LABEL BYTE
        ENDIF
    ENDIF
    mov rdi, [rsp+0C0h]
    cmp dword ptr [vd_copy_xsave], 0
    je restore_legacy
    mov eax, dword ptr [vd_copy_mask_low]
    mov edx, dword ptr [vd_copy_mask_high]
    db 048h
    xrstor [rdi]
    jmp restore_copy_gpr
restore_legacy:
    db 048h
    fxrstor [rdi]
restore_copy_gpr:
    mov rax, [rsp+0B8h]
    push rax
    popfq
    mov rax, [rsp+40h]
    mov rcx, [rsp+48h]
    mov rdx, [rsp+50h]
    mov rbx, [rsp+58h]
    mov rsi, [rsp+68h]
    mov rdi, [rsp+70h]
    mov r8, [rsp+78h]
    mov r9, [rsp+80h]
    mov r10, [rsp+88h]
    mov r11, [rsp+90h]
    mov r12, [rsp+98h]
    mov r13, [rsp+0A0h]
    mov r14, [rsp+0A8h]
    mov r15, [rsp+0B0h]
    lea rsp, [rbp+0E00h]
    pop rbp
    IF role EQ 0
        ret
    ELSE
        jmp qword ptr [original_symbol]
    ENDIF
proc_name ENDP
ENDM

VD_CALL_WRAPPER VdCopyHook_Thunk, vd_copy_original, 0, rcx, rdx, r8
VD_CALL_WRAPPER VdRingHook_P1Thunk, vd_ring_p1_original, 1, r14, r15, rbx
VD_CALL_WRAPPER VdRingHook_P2Thunk, vd_ring_p2_original, 2, rbx, r12, r14

END
