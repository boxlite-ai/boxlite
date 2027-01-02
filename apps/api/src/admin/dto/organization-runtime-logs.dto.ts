import { ApiProperty, ApiSchema } from '@nestjs/swagger'
import { IsBoolean, IsDefined } from 'class-validator'

@ApiSchema({ name: 'AdminOrganizationRuntimeLogs' })
export class AdminOrganizationRuntimeLogsDto {
  @ApiProperty({ description: 'Collect non-TTY runtime logs for new boots in this organization.' })
  @IsDefined()
  @IsBoolean()
  runtimeLogsEnabled: boolean
}
