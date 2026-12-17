import { ApiProperty, ApiSchema } from '@nestjs/swagger'
import { IsBoolean, IsDefined } from 'class-validator'

@ApiSchema({ name: 'AdminOrganizationRuntimeLogs' })
export class AdminOrganizationRuntimeLogsDto {
  @ApiProperty({ description: 'Collect non-TTY main process runtime logs for new boots in this organization.' })
  @IsDefined()
  @IsBoolean()
  mainLogsEnabled: boolean

  @ApiProperty({ description: 'Collect non-TTY exec and SSH command runtime logs for new boots in this organization.' })
  @IsDefined()
  @IsBoolean()
  execLogsEnabled: boolean
}
