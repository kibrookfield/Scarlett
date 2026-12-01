; Adapted from the GPL-3.0 VIctory gta6_mempatch synthetic state harness.
; Self-test helpers.
; VdCopyHook_TestState(code, in, out): loads every GPR except rsp, RFLAGS and YMM0-15
; from a CpuState, calls code, then stores the same state into out.
; CpuState: gpr[16] at 0 (rax rcx rdx rbx rsp rbp rsi rdi r8-r15), rflags at 128, ymm[16] at 160.

EXTERN vd_copy_test_avx512:DWORD
EXTERN vd_copy_test_pattern:BYTE
EXTERN vd_ring_entry_state:BYTE

.code

VdCopyHook_TestState PROC
    push rbx
    push rbp
    push rsi
    push rdi
    push r12
    push r13
    push r14
    push r15
    sub rsp, 360
    mov [rsp+64], rcx
    mov [rsp+72], rdx
    mov [rsp+80], r8
    stmxcsr dword ptr [rsp+88]
    fnstcw word ptr [rsp+92]
    movdqu xmmword ptr [rsp+96], xmm6
    movdqu xmmword ptr [rsp+112], xmm7
    movdqu xmmword ptr [rsp+128], xmm8
    movdqu xmmword ptr [rsp+144], xmm9
    movdqu xmmword ptr [rsp+160], xmm10
    movdqu xmmword ptr [rsp+176], xmm11
    movdqu xmmword ptr [rsp+192], xmm12
    movdqu xmmword ptr [rsp+208], xmm13
    movdqu xmmword ptr [rsp+224], xmm14
    movdqu xmmword ptr [rsp+240], xmm15
    mov rax, rdx
    ldmxcsr dword ptr [rax+136]
    fldcw word ptr [rax+144]
    vmovdqu ymm0, ymmword ptr [rax+160]
    vmovdqu ymm1, ymmword ptr [rax+192]
    vmovdqu ymm2, ymmword ptr [rax+224]
    vmovdqu ymm3, ymmword ptr [rax+256]
    vmovdqu ymm4, ymmword ptr [rax+288]
    vmovdqu ymm5, ymmword ptr [rax+320]
    vmovdqu ymm6, ymmword ptr [rax+352]
    vmovdqu ymm7, ymmword ptr [rax+384]
    vmovdqu ymm8, ymmword ptr [rax+416]
    vmovdqu ymm9, ymmword ptr [rax+448]
    vmovdqu ymm10, ymmword ptr [rax+480]
    vmovdqu ymm11, ymmword ptr [rax+512]
    vmovdqu ymm12, ymmword ptr [rax+544]
    vmovdqu ymm13, ymmword ptr [rax+576]
    vmovdqu ymm14, ymmword ptr [rax+608]
    vmovdqu ymm15, ymmword ptr [rax+640]
    cmp dword ptr [vd_copy_test_avx512], 0
    je load_gpr
    vpbroadcastq zmm0, qword ptr [rax+160]
    vpbroadcastq zmm1, qword ptr [rax+168]
    vpbroadcastq zmm2, qword ptr [rax+176]
    vpbroadcastq zmm3, qword ptr [rax+184]
    vpbroadcastq zmm4, qword ptr [rax+192]
    vpbroadcastq zmm5, qword ptr [rax+200]
    vpbroadcastq zmm6, qword ptr [rax+208]
    vpbroadcastq zmm7, qword ptr [rax+216]
    vpbroadcastq zmm8, qword ptr [rax+224]
    vpbroadcastq zmm9, qword ptr [rax+232]
    vpbroadcastq zmm10, qword ptr [rax+240]
    vpbroadcastq zmm11, qword ptr [rax+248]
    vpbroadcastq zmm12, qword ptr [rax+256]
    vpbroadcastq zmm13, qword ptr [rax+264]
    vpbroadcastq zmm14, qword ptr [rax+272]
    vpbroadcastq zmm15, qword ptr [rax+280]
    vpbroadcastq zmm16, qword ptr [rax+288]
    vpbroadcastq zmm17, qword ptr [rax+296]
    vpbroadcastq zmm18, qword ptr [rax+304]
    vpbroadcastq zmm19, qword ptr [rax+312]
    vpbroadcastq zmm20, qword ptr [rax+320]
    vpbroadcastq zmm21, qword ptr [rax+328]
    vpbroadcastq zmm22, qword ptr [rax+336]
    vpbroadcastq zmm23, qword ptr [rax+344]
    vpbroadcastq zmm24, qword ptr [rax+352]
    vpbroadcastq zmm25, qword ptr [rax+360]
    vpbroadcastq zmm26, qword ptr [rax+368]
    vpbroadcastq zmm27, qword ptr [rax+376]
    vpbroadcastq zmm28, qword ptr [rax+384]
    vpbroadcastq zmm29, qword ptr [rax+392]
    vpbroadcastq zmm30, qword ptr [rax+400]
    vpbroadcastq zmm31, qword ptr [rax+408]
    kmovw k0, word ptr [rax+160]
    kmovw k1, word ptr [rax+162]
    kmovw k2, word ptr [rax+164]
    kmovw k3, word ptr [rax+166]
    kmovw k4, word ptr [rax+168]
    kmovw k5, word ptr [rax+170]
    kmovw k6, word ptr [rax+172]
    kmovw k7, word ptr [rax+174]
load_gpr:
    push qword ptr [rax+128]
    popfq
    mov rcx, [rax+8]
    mov rdx, [rax+16]
    mov rbx, [rax+24]
    mov rbp, [rax+40]
    mov rsi, [rax+48]
    mov rdi, [rax+56]
    mov r8, [rax+64]
    mov r9, [rax+72]
    mov r10, [rax+80]
    mov r11, [rax+88]
    mov r12, [rax+96]
    mov r13, [rax+104]
    mov r14, [rax+112]
    mov r15, [rax+120]
    mov rax, [rax]
    call qword ptr [rsp+64]
    push rax
    mov rax, [rsp+88]
    mov [rax+8], rcx
    mov [rax+16], rdx
    mov [rax+24], rbx
    mov [rax+40], rbp
    mov [rax+48], rsi
    mov [rax+56], rdi
    mov [rax+64], r8
    mov [rax+72], r9
    mov [rax+80], r10
    mov [rax+88], r11
    mov [rax+96], r12
    mov [rax+104], r13
    mov [rax+112], r14
    mov [rax+120], r15
    pop qword ptr [rax]
    pushfq
    pop qword ptr [rax+128]
    stmxcsr dword ptr [rax+136]
    fnstcw word ptr [rax+144]
    vmovdqu ymmword ptr [rax+160], ymm0
    vmovdqu ymmword ptr [rax+192], ymm1
    vmovdqu ymmword ptr [rax+224], ymm2
    vmovdqu ymmword ptr [rax+256], ymm3
    vmovdqu ymmword ptr [rax+288], ymm4
    vmovdqu ymmword ptr [rax+320], ymm5
    vmovdqu ymmword ptr [rax+352], ymm6
    vmovdqu ymmword ptr [rax+384], ymm7
    vmovdqu ymmword ptr [rax+416], ymm8
    vmovdqu ymmword ptr [rax+448], ymm9
    vmovdqu ymmword ptr [rax+480], ymm10
    vmovdqu ymmword ptr [rax+512], ymm11
    vmovdqu ymmword ptr [rax+544], ymm12
    vmovdqu ymmword ptr [rax+576], ymm13
    vmovdqu ymmword ptr [rax+608], ymm14
    vmovdqu ymmword ptr [rax+640], ymm15
    lea rdi, [rax+2C0h]
    xor ecx, ecx
    xgetbv
    db 048h
    xsave [rdi]
    vzeroupper
    movdqu xmm6, xmmword ptr [rsp+96]
    movdqu xmm7, xmmword ptr [rsp+112]
    movdqu xmm8, xmmword ptr [rsp+128]
    movdqu xmm9, xmmword ptr [rsp+144]
    movdqu xmm10, xmmword ptr [rsp+160]
    movdqu xmm11, xmmword ptr [rsp+176]
    movdqu xmm12, xmmword ptr [rsp+192]
    movdqu xmm13, xmmword ptr [rsp+208]
    movdqu xmm14, xmmword ptr [rsp+224]
    movdqu xmm15, xmmword ptr [rsp+240]
    ldmxcsr dword ptr [rsp+88]
    fldcw word ptr [rsp+92]
    add rsp, 360
    pop r15
    pop r14
    pop r13
    pop r12
    pop rdi
    pop rsi
    pop rbp
    pop rbx
    ret
VdCopyHook_TestState ENDP

; Trashes every volatile register, the upper halves of YMM6-15 and the status flags.
VdCopyHook_TestClobber PROC
    sub rsp, 8
    mov dword ptr [rsp], 1F80h
    ldmxcsr dword ptr [rsp]
    fninit
    add rsp, 8
    mov eax, 1
    test eax, eax
    vpcmpeqd ymm0, ymm0, ymm0
    vmovdqa ymm1, ymm0
    vmovdqa ymm2, ymm0
    vmovdqa ymm3, ymm0
    vmovdqa ymm4, ymm0
    vmovdqa ymm5, ymm0
    vinsertf128 ymm6, ymm6, xmm0, 1
    vinsertf128 ymm7, ymm7, xmm0, 1
    vinsertf128 ymm8, ymm8, xmm0, 1
    vinsertf128 ymm9, ymm9, xmm0, 1
    vinsertf128 ymm10, ymm10, xmm0, 1
    vinsertf128 ymm11, ymm11, xmm0, 1
    vinsertf128 ymm12, ymm12, xmm0, 1
    vinsertf128 ymm13, ymm13, xmm0, 1
    vinsertf128 ymm14, ymm14, xmm0, 1
    vinsertf128 ymm15, ymm15, xmm0, 1
    cmp dword ptr [vd_copy_test_avx512], 0
    je clobber_gpr
    vpxord zmm0, zmm0, zmm0
    vmovdqa64 zmm1, zmm0
    vmovdqa64 zmm2, zmm0
    vmovdqa64 zmm3, zmm0
    vmovdqa64 zmm4, zmm0
    vmovdqa64 zmm5, zmm0
    vmovdqa64 zmm6, zmm0
    vmovdqa64 zmm7, zmm0
    vmovdqa64 zmm8, zmm0
    vmovdqa64 zmm9, zmm0
    vmovdqa64 zmm10, zmm0
    vmovdqa64 zmm11, zmm0
    vmovdqa64 zmm12, zmm0
    vmovdqa64 zmm13, zmm0
    vmovdqa64 zmm14, zmm0
    vmovdqa64 zmm15, zmm0
    vmovdqa64 zmm16, zmm0
    vmovdqa64 zmm17, zmm0
    vmovdqa64 zmm18, zmm0
    vmovdqa64 zmm19, zmm0
    vmovdqa64 zmm20, zmm0
    vmovdqa64 zmm21, zmm0
    vmovdqa64 zmm22, zmm0
    vmovdqa64 zmm23, zmm0
    vmovdqa64 zmm24, zmm0
    vmovdqa64 zmm25, zmm0
    vmovdqa64 zmm26, zmm0
    vmovdqa64 zmm27, zmm0
    vmovdqa64 zmm28, zmm0
    vmovdqa64 zmm29, zmm0
    vmovdqa64 zmm30, zmm0
    vmovdqa64 zmm31, zmm0
    kxorw k0, k0, k0
    kxorw k1, k1, k1
    kxorw k2, k2, k2
    kxorw k3, k3, k3
    kxorw k4, k4, k4
    kxorw k5, k5, k5
    kxorw k6, k6, k6
    kxorw k7, k7, k7
clobber_gpr:
    mov rax, 0BAD0BAD0BAD0001h
    mov rcx, 0BAD0BAD0BAD0002h
    mov rdx, 0BAD0BAD0BAD0003h
    mov r8, 0BAD0BAD0BAD0004h
    mov r9, 0BAD0BAD0BAD0005h
    mov r10, 0BAD0BAD0BAD0006h
    mov r11, 0BAD0BAD0BAD0007h
    ret
VdCopyHook_TestClobber ENDP

; Seed nonzero post-original state, after any CRT VZEROUPPER, so every saved
; vector/opmask component is actually changed by the observer's clobber.
VdCopyHook_TestPostState PROC
    lea r11, [vd_copy_test_pattern]
    cmp dword ptr [vd_copy_test_avx512], 0
    je post_ymm
    vmovdqu64 zmm0, zmmword ptr [r11+0]
    vmovdqu64 zmm1, zmmword ptr [r11+64]
    vmovdqu64 zmm2, zmmword ptr [r11+128]
    vmovdqu64 zmm3, zmmword ptr [r11+192]
    vmovdqu64 zmm4, zmmword ptr [r11+256]
    vmovdqu64 zmm5, zmmword ptr [r11+320]
    vmovdqu64 zmm6, zmmword ptr [r11+384]
    vmovdqu64 zmm7, zmmword ptr [r11+448]
    vmovdqu64 zmm8, zmmword ptr [r11+512]
    vmovdqu64 zmm9, zmmword ptr [r11+576]
    vmovdqu64 zmm10, zmmword ptr [r11+640]
    vmovdqu64 zmm11, zmmword ptr [r11+704]
    vmovdqu64 zmm12, zmmword ptr [r11+768]
    vmovdqu64 zmm13, zmmword ptr [r11+832]
    vmovdqu64 zmm14, zmmword ptr [r11+896]
    vmovdqu64 zmm15, zmmword ptr [r11+960]
    vmovdqu64 zmm16, zmmword ptr [r11+1024]
    vmovdqu64 zmm17, zmmword ptr [r11+1088]
    vmovdqu64 zmm18, zmmword ptr [r11+1152]
    vmovdqu64 zmm19, zmmword ptr [r11+1216]
    vmovdqu64 zmm20, zmmword ptr [r11+1280]
    vmovdqu64 zmm21, zmmword ptr [r11+1344]
    vmovdqu64 zmm22, zmmword ptr [r11+1408]
    vmovdqu64 zmm23, zmmword ptr [r11+1472]
    vmovdqu64 zmm24, zmmword ptr [r11+1536]
    vmovdqu64 zmm25, zmmword ptr [r11+1600]
    vmovdqu64 zmm26, zmmword ptr [r11+1664]
    vmovdqu64 zmm27, zmmword ptr [r11+1728]
    vmovdqu64 zmm28, zmmword ptr [r11+1792]
    vmovdqu64 zmm29, zmmword ptr [r11+1856]
    vmovdqu64 zmm30, zmmword ptr [r11+1920]
    vmovdqu64 zmm31, zmmword ptr [r11+1984]
    kmovw k0, word ptr [r11+0]
    kmovw k1, word ptr [r11+2]
    kmovw k2, word ptr [r11+4]
    kmovw k3, word ptr [r11+6]
    kmovw k4, word ptr [r11+8]
    kmovw k5, word ptr [r11+10]
    kmovw k6, word ptr [r11+12]
    kmovw k7, word ptr [r11+14]
    ret
post_ymm:
    vmovdqu ymm0, ymmword ptr [r11+0]
    vmovdqu ymm1, ymmword ptr [r11+64]
    vmovdqu ymm2, ymmword ptr [r11+128]
    vmovdqu ymm3, ymmword ptr [r11+192]
    vmovdqu ymm4, ymmword ptr [r11+256]
    vmovdqu ymm5, ymmword ptr [r11+320]
    vmovdqu ymm6, ymmword ptr [r11+384]
    vmovdqu ymm7, ymmword ptr [r11+448]
    vmovdqu ymm8, ymmword ptr [r11+512]
    vmovdqu ymm9, ymmword ptr [r11+576]
    vmovdqu ymm10, ymmword ptr [r11+640]
    vmovdqu ymm11, ymmword ptr [r11+704]
    vmovdqu ymm12, ymmword ptr [r11+768]
    vmovdqu ymm13, ymmword ptr [r11+832]
    vmovdqu ymm14, ymmword ptr [r11+896]
    vmovdqu ymm15, ymmword ptr [r11+960]
    ret
VdCopyHook_TestPostState ENDP
; Capture the untouched helper-entry registers/state before C++ prologues.
; This test leaf makes no calls and restores all scratch state before return.
VdCopyHook_TestCaptureEntry PROC
    push rax
    lea rax, [vd_ring_entry_state]
    mov [rax+8], rcx
    mov [rax+16], rdx
    mov [rax+24], rbx
    mov [rax+40], rbp
    mov [rax+48], rsi
    mov [rax+56], rdi
    mov [rax+64], r8
    mov [rax+72], r9
    mov [rax+80], r10
    mov [rax+88], r11
    mov [rax+96], r12
    mov [rax+104], r13
    mov [rax+112], r14
    mov [rax+120], r15
    pop qword ptr [rax]
    pushfq
    pop qword ptr [rax+128]
    stmxcsr dword ptr [rax+136]
    fnstcw word ptr [rax+144]
    vmovdqu ymmword ptr [rax+160], ymm0
    vmovdqu ymmword ptr [rax+192], ymm1
    vmovdqu ymmword ptr [rax+224], ymm2
    vmovdqu ymmword ptr [rax+256], ymm3
    vmovdqu ymmword ptr [rax+288], ymm4
    vmovdqu ymmword ptr [rax+320], ymm5
    vmovdqu ymmword ptr [rax+352], ymm6
    vmovdqu ymmword ptr [rax+384], ymm7
    vmovdqu ymmword ptr [rax+416], ymm8
    vmovdqu ymmword ptr [rax+448], ymm9
    vmovdqu ymmword ptr [rax+480], ymm10
    vmovdqu ymmword ptr [rax+512], ymm11
    vmovdqu ymmword ptr [rax+544], ymm12
    vmovdqu ymmword ptr [rax+576], ymm13
    vmovdqu ymmword ptr [rax+608], ymm14
    vmovdqu ymmword ptr [rax+640], ymm15
    lea rdi, [rax+2C0h]
    xor ecx, ecx
    xgetbv
    db 048h
    xsave [rdi]
    lea rax, [vd_ring_entry_state]
    mov rdi, [rax+56]
    mov rcx, [rax+8]
    mov rdx, [rax+16]
    push qword ptr [rax+128]
    popfq
    mov rax, [rax]
    ret
VdCopyHook_TestCaptureEntry ENDP

END
