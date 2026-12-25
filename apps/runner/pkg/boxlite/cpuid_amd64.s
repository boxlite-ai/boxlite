// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

#include "textflag.h"

// func cpuidCount(eax, ecx uint32) (a, b, c, d uint32)
TEXT ·cpuidCount(SB), NOSPLIT, $0-24
	MOVL eax+0(FP), AX
	MOVL ecx+4(FP), CX
	CPUID
	MOVL AX, a+8(FP)
	MOVL BX, b+12(FP)
	MOVL CX, c+16(FP)
	MOVL DX, d+20(FP)
	RET
