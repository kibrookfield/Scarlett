EXTERN vd_phase_one_original:QWORD
EXTERN vd_phase_two_original:QWORD
EXTERN vd_copy_xsave:DWORD
EXTERN vd_copy_mask_low:DWORD
EXTERN vd_copy_mask_high:DWORD
EXTERN vd_copy_state_bytes:DWORD
EXTERN VdPhase_Begin:PROC
EXTERN VdPhase_End:PROC
.code
VdPhase_SaveFlags PROC FRAME
 pushfq
 .allocstack 8
 .endprolog
 mov rax,[rsp]
 add rsp,8
 ret
VdPhase_SaveFlags ENDP
VdPhase_RestoreFlags PROC FRAME
 push rcx
 .allocstack 8
 .endprolog
 popfq
 ret
VdPhase_RestoreFlags ENDP
PHASE_SAVE MACRO
LOCAL legacy, done
 mov [rsp+40h],rax
 mov [rsp+48h],rcx
 mov [rsp+50h],rdx
 mov [rsp+58h],rbx
 mov [rsp+60h],rbp
 mov [rsp+68h],rsi
 mov [rsp+78h],r8
 mov [rsp+80h],r9
 mov [rsp+88h],r10
 mov [rsp+90h],r11
 mov [rsp+98h],r12
 mov [rsp+0A0h],r13
 mov [rsp+0A8h],r14
 mov [rsp+0B0h],r15
 call VdPhase_SaveFlags
 mov [rsp+0B8h],rax
 lea rdi,[rsp+13Fh]
 and rdi,-64
 mov [rsp+0C0h],rdi
 cld
 cmp dword ptr [vd_copy_xsave],0
 je legacy
 xor eax,eax
 mov ecx,dword ptr [vd_copy_state_bytes]
 add ecx,7
 shr ecx,3
 rep stosq
 mov rdi,[rsp+0C0h]
 mov eax,dword ptr [vd_copy_mask_low]
 mov edx,dword ptr [vd_copy_mask_high]
 db 048h
 xsave [rdi]
 jmp done
legacy:
 db 048h
 fxsave [rdi]
done:
ENDM
PHASE_RESTORE MACRO
LOCAL legacy, done
 mov rdi,[rsp+0C0h]
 cmp dword ptr [vd_copy_xsave],0
 je legacy
 mov eax,dword ptr [vd_copy_mask_low]
 mov edx,dword ptr [vd_copy_mask_high]
 db 048h
 xrstor [rdi]
 jmp done
legacy:
 db 048h
 fxrstor [rdi]
done:
 mov rcx,[rsp+0B8h]
 call VdPhase_RestoreFlags
 mov rax,[rsp+40h]
 mov rcx,[rsp+48h]
 mov rdx,[rsp+50h]
 mov rbx,[rsp+58h]
 mov rbp,[rsp+60h]
 mov rsi,[rsp+68h]
 mov r8,[rsp+78h]
 mov r9,[rsp+80h]
 mov r10,[rsp+88h]
 mov r11,[rsp+90h]
 mov r12,[rsp+98h]
 mov r13,[rsp+0A0h]
 mov r14,[rsp+0A8h]
 mov r15,[rsp+0B0h]
 mov rdi,[rsp+70h]
ENDM
PHASE_WRAPPER MACRO name, original, phase
 name PROC FRAME
 lea rsp,[rsp-0E08h]
 .allocstack 0E08h
 mov [rsp+70h],rdi
 .savereg rdi,70h
 .endprolog
 PHASE_SAVE
 mov rcx,[rsp+48h]
 mov edx,phase
 lea r8,[rsp+0D80h]
 call VdPhase_Begin
 PHASE_RESTORE
 IFDEF VD_COPY_HOOK_TESTING
 PUBLIC name&_BeforeOriginal
 name&_BeforeOriginal LABEL BYTE
 ENDIF
 call qword ptr [original]
 IFDEF VD_COPY_HOOK_TESTING
 PUBLIC name&_AfterOriginal
 name&_AfterOriginal LABEL BYTE
 ENDIF
 PHASE_SAVE
 lea rcx,[rsp+0D80h]
 call VdPhase_End
 PHASE_RESTORE
 IFDEF VD_COPY_HOOK_TESTING
 PUBLIC name&_BeforeDeallocate
 name&_BeforeDeallocate LABEL BYTE
 ENDIF
 lea rsp,[rsp+0E08h]
 IFDEF VD_COPY_HOOK_TESTING
 PUBLIC name&_Return
 name&_Return LABEL BYTE
 ENDIF
 ret
 name ENDP
ENDM
PHASE_WRAPPER VdPhase_OneThunk,vd_phase_one_original,1
PHASE_WRAPPER VdPhase_TwoThunk,vd_phase_two_original,2
END
